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
    let name = iface_name.as_bytes();
    if name.len() >= libc::IFNAMSIZ || name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid interface name",
        ));
    }

    // SAFETY: plain socket creation, the result is checked below
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a freshly created, valid file descriptor that nothing else owns
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };

    let mut info = EthtoolTsInfo {
        cmd: ETHTOOL_GET_TS_INFO,
        ..Default::default()
    };
    // SAFETY: ifreq is a plain C struct for which all zeroes is a valid value
    let mut ifreq: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, src) in ifreq.ifr_name.iter_mut().zip(name) {
        *dst = *src as libc::c_char;
    }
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

/// Whether the network interface has a link (carrier), `None` if that is unknown. Reads sysfs, so it takes
/// a few microseconds.
pub(crate) fn link_up(interface: &str) -> Option<bool> {
    match std::fs::read_to_string(format!("/sys/class/net/{interface}/carrier")) {
        Ok(carrier) => Some(carrier.trim() == "1"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        // reading the carrier of an interface that is down fails with EINVAL
        Err(_) => Some(false),
    }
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
}
