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

use crate::error::{ClockCreationError, ClockCreationResult, ConfigError, ConfigResult};
use pnet::datalink::{self, NetworkInterface};
use std::{
    io,
    net::IpAddr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    sync::OnceLock,
};

/// `ETHTOOL_GET_TS_INFO` from `linux/ethtool.h`
const ETHTOOL_GET_TS_INFO: u32 = 0x41;

/// `struct ethtool_ts_info` from `linux/ethtool.h`
#[repr(C)]
#[derive(Default)]
struct EthtoolTsInfo {
    cmd: u32,
    so_timestamping: u32,
    phc_index: i32,
    tx_types: u32,
    tx_reserved: [u32; 3],
    rx_filters: u32,
    rx_reserved: [u32; 3],
}

/// Returns `Some("/dev/ptpX")` if the interface has a PTP hardware clock, `None` if not.
///
/// This asks the kernel directly (the same query `ethtool -T` makes), so it does not depend on any
/// external tools.
pub fn phc_device_for_interface(iface: &NetworkInterface) -> ClockCreationResult<Option<PathBuf>> {
    let phc_index = phc_index(&iface.name)
        .map_err(|e| ClockCreationError::PtpCapabilities(format!("{}: {e}", iface.name)))?;
    Ok(phc_index.map(|index| PathBuf::from(format!("/dev/ptp{index}"))))
}

fn phc_index(iface_name: &str) -> io::Result<Option<u32>> {
    let mut ifreq = ifreq_for(iface_name)?;
    let socket = control_socket()?;

    let mut info = EthtoolTsInfo {
        cmd: ETHTOOL_GET_TS_INFO,
        ..Default::default()
    };
    ifreq.ifr_ifru.ifru_data = (&mut info as *mut EthtoolTsInfo).cast();

    // SAFETY: ifreq points to a valid ethtool_ts_info that outlives the call
    let res = unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCETHTOOL, &mut ifreq) };
    if res < 0 {
        let e = io::Error::last_os_error();
        // devices without any timestamping support
        if e.raw_os_error() == Some(libc::EOPNOTSUPP) {
            return Ok(None);
        }
        return Err(e);
    }

    Ok(u32::try_from(info.phc_index).ok())
}

pub fn find_ptp_interfaces() -> Vec<NetworkInterface> {
    let mut out = Vec::new();
    for iface in datalink::interfaces() {
        if let Ok(Some(_)) = phc_device_for_interface(&iface) {
            out.push(iface);
        }
    }
    out
}

pub fn find_nic_with_name(name: impl AsRef<str>) -> ConfigResult<NetworkInterface> {
    find_nic(name.as_ref()).ok_or_else(|| ConfigError::NoSuchNIC(name.as_ref().to_owned()))
}

pub fn find_clock_nic_with_name(name: impl AsRef<str>) -> ClockCreationResult<NetworkInterface> {
    find_nic(name.as_ref()).ok_or_else(|| ClockCreationError::NoSuchNIC(name.as_ref().to_owned()))
}

fn find_nic(name: &str) -> Option<NetworkInterface> {
    datalink::interfaces()
        .into_iter()
        .find(|it| it.name == name)
}

pub fn find_nic_for_ip(ip: IpAddr) -> ConfigResult<NetworkInterface> {
    for iface in datalink::interfaces() {
        for ipn in &iface.ips {
            if ipn.ip() == ip {
                return Ok(iface);
            }
        }
    }

    Err(ConfigError::NoSuchNIC(ip.to_string()))
}

/// Whether the network interface has a link, `None` if that is unknown (e.g. no such interface).
///
/// Asks the kernel with `SIOCGIFFLAGS` (up and operational: `IFF_UP` and `IFF_RUNNING`), which is answered
/// under RCU and takes a few microseconds. Reading `/sys/class/net/<if>/carrier` instead needs the RTNL
/// lock and retries while anyone else holds it (e.g. while a network namespace or an interface is created or
/// deleted), which stalled every sender thread at the same time for tens of milliseconds and more.
pub(crate) fn link_up(interface: &str) -> Option<bool> {
    let flags = interface_flags(interface).ok()?;
    Some(flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0)
}

/// The flags of a network interface (`SIOCGIFFLAGS`, the lower 16 bits).
fn interface_flags(iface_name: &str) -> io::Result<libc::c_int> {
    static SOCKET: OnceLock<OwnedFd> = OnceLock::new();
    let mut ifreq = ifreq_for(iface_name)?;
    let socket = match SOCKET.get() {
        Some(socket) => socket,
        // a failure (e.g. no file descriptors left) is not kept, the next query tries again; if two
        // threads get here at the same time, one of the sockets is closed again
        None => {
            let socket = control_socket()?;
            SOCKET.get_or_init(|| socket)
        }
    };
    // SAFETY: ifreq is a valid struct ifreq that outlives the call
    let res = unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFFLAGS, &mut ifreq) };
    if res < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: SIOCGIFFLAGS filled in ifru_flags; the kernel passes the flags as a C short
    Ok(unsafe { ifreq.ifr_ifru.ifru_flags } as u16 as libc::c_int)
}

/// A datagram socket for interface ioctls.
fn control_socket() -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation, the result is checked below
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly created, valid file descriptor that nothing else owns
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A zeroed `struct ifreq` naming the interface.
fn ifreq_for(iface_name: &str) -> io::Result<libc::ifreq> {
    let name = iface_name.as_bytes();
    if name.len() >= libc::IFNAMSIZ || name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid interface name",
        ));
    }
    // SAFETY: ifreq is a plain C struct for which all zeroes is a valid value
    let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in ifreq.ifr_name.iter_mut().zip(name) {
        *dst = *src as libc::c_char;
    }
    Ok(ifreq)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::fs;

    #[test]
    fn phc_lookup_matches_sysfs() {
        for iface in datalink::interfaces() {
            let phc = phc_device_for_interface(&iface).expect("PTP capabilities queried");
            // where the driver reports a PHC and the kernel exposes the device's one in sysfs, both
            // must agree. Either may be missing: some drivers register a clock they do not use for
            // timestamping (e.g. Wi-Fi), and virtual interfaces (macvlan, VLAN) report their parent's
            // PHC but have no device in sysfs.
            let sysfs = fs::read_dir(format!("/sys/class/net/{}/device/ptp", iface.name))
                .ok()
                .and_then(|mut dir| dir.next())
                .and_then(|entry| entry.ok())
                .map(|entry| PathBuf::from("/dev").join(entry.file_name()));
            if let (Some(phc), Some(sysfs)) = (&phc, &sysfs) {
                assert_eq!(phc, sysfs, "{}", iface.name);
            }
            if iface.is_loopback() {
                assert_eq!(phc, None);
            }
        }
    }

    #[test]
    fn invalid_interface_names_are_rejected() {
        assert!(phc_index("an-interface-name-that-is-too-long").is_err());
        assert!(phc_index("eth\0x").is_err());
    }

    #[test]
    fn link_state_matches_sysfs() {
        for iface in datalink::interfaces() {
            let carrier = fs::read_to_string(format!("/sys/class/net/{}/carrier", iface.name));
            let operstate = fs::read_to_string(format!("/sys/class/net/{}/operstate", iface.name))
                .unwrap_or_default();
            let link = link_up(&iface.name);
            match carrier {
                // carrier and operational (up or, for virtual devices, unknown) = link
                Ok(c) if c.trim() == "1" && matches!(operstate.trim(), "up" | "unknown") => {
                    assert_eq!(link, Some(true), "{}", iface.name)
                }
                Ok(c) if c.trim() == "0" => assert_eq!(link, Some(false), "{}", iface.name),
                // reading the carrier of an interface that is down fails with EINVAL
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                    assert_eq!(link, Some(false), "{}", iface.name)
                }
                _ => {}
            }
        }
        let lo = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback interface");
        assert_eq!(link_up(&lo.name), Some(true));
    }

    #[test]
    fn link_state_of_unknown_interfaces_is_unknown() {
        assert_eq!(link_up("no-such-if0"), None);
        assert_eq!(link_up("an-interface-name-that-is-too-long"), None);
        assert_eq!(link_up("eth\0x"), None);
    }

    /// Runs `ip` with `args`, true if it succeeded.
    fn ip(args: &[&str]) -> bool {
        std::process::Command::new("ip")
            .args(args)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|it| it.success())
    }

    /// Reading the link state must not wait for the RTNL lock, which the kernel holds while network
    /// namespaces or interfaces are created or deleted: every sender checks its links on its sending
    /// thread.
    #[test]
    #[ignore = "needs root: creates and deletes network namespaces to keep the RTNL lock busy"]
    fn link_state_does_not_wait_for_the_rtnl_lock() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            thread,
            time::{Duration, Instant},
        };

        let lo = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback interface");
        let stop = Arc::new(AtomicBool::new(false));
        let cycles = Arc::new(AtomicUsize::new(0));
        let load: Vec<_> = (0..2)
            .map(|k| {
                let (stop, cycles) = (stop.clone(), cycles.clone());
                thread::spawn(move || {
                    let (a, b) = (format!("aes67-rtnl-a{k}"), format!("aes67-rtnl-b{k}"));
                    while !stop.load(Ordering::Relaxed) {
                        if ip(&["netns", "add", &a]) && ip(&["netns", "add", &b]) {
                            cycles.fetch_add(1, Ordering::Relaxed);
                        }
                        ip(&[
                            "-n", &a, "link", "add", "v0", "type", "veth", "peer", "name", "v1",
                            "netns", &b,
                        ]);
                        ip(&["netns", "del", &a]);
                        ip(&["netns", "del", &b]);
                    }
                })
            })
            .collect();

        let mut durations = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let start = Instant::now();
            assert_eq!(link_up(&lo.name), Some(true));
            durations.push(start.elapsed());
            thread::sleep(Duration::from_micros(500));
        }
        stop.store(true, Ordering::Relaxed);
        for it in load {
            it.join().expect("load thread");
        }

        assert!(
            cycles.load(Ordering::Relaxed) > 0,
            "no network namespace created, run as root"
        );
        durations.sort();
        let slow = durations
            .iter()
            .filter(|it| **it > Duration::from_millis(1))
            .count();
        let max = durations.last().copied().unwrap_or_default();
        println!(
            "{} reads, {slow} over 1 ms, longest {max:?}, {} namespace cycles",
            durations.len(),
            cycles.load(Ordering::Relaxed)
        );
        assert!(
            slow <= 2,
            "{slow} of {} link state reads took over 1 ms (longest {max:?})",
            durations.len()
        );
    }
}
