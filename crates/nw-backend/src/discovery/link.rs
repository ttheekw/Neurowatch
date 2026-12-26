//! What the makers' link-local discovery protocols (SADP, Dahua's
//! `DHDiscover`, the Xiongmai discovery) share: the sockets they send and
//! listen on, and which advertised addresses and MAC addresses mean a device.
//!
//! These protocols reach every device on the recorder's Layer 2 segment
//! (same switch or VLAN), whatever IP network it is configured for: a search
//! goes to a multicast group or the limited broadcast address, and devices
//! answer to the group, to the broadcast address or to the sender. A device
//! whose advertised address is outside every network of this computer is
//! listed as on the wrong subnet; it is never contacted over HTTP, ONVIF or
//! RTSP. All of it is ordinary UDP: no administrator rights, no capture
//! driver.

use std::net::{Ipv4Addr, SocketAddr};

/// The limited broadcast address: every device on the link, any network.
pub const BROADCAST: Ipv4Addr = Ipv4Addr::BROADCAST;

/// A socket for one maker's search (and, in `super::ip_fix`, an address
/// change): bound to `iface` (none: any address, as tests on loopback do)
/// so its multicast and broadcast leave on that interface, with broadcast
/// allowed and multicast kept on the link.
pub fn sender(iface: Option<Ipv4Addr>) -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(true)?;
    socket.set_broadcast(true)?;
    socket.bind(&SocketAddr::from((iface.unwrap_or(Ipv4Addr::UNSPECIFIED), 0)).into())?;
    if let Some(iface) = iface {
        socket.set_multicast_if_v4(&iface)?;
        socket.set_multicast_ttl_v4(2)?;
        // A camera simulator on this machine answers like a real camera.
        socket.set_multicast_loop_v4(true)?;
    }
    tokio::net::UdpSocket::from_std(socket.into())
}

/// A socket on `port` of every address that receives what devices send to
/// the group `group` (joined on `iface`) or broadcast. The maker's own tools
/// may hold the port too, so it is shared.
pub fn listener(
    group: Option<Ipv4Addr>,
    iface: Ipv4Addr,
    port: u16,
) -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.set_broadcast(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    if let Some(group) = group {
        socket.join_multicast_v4(&group, &iface)?;
    }
    tokio::net::UdpSocket::from_std(socket.into())
}

/// Can a device have this address? Unspecified, loopback, multicast and
/// broadcast addresses are not one (a device without an address reports
/// `0.0.0.0`). Factory `192.0.0.64`, link-local `169.254.x.x` and any other
/// unicast address are.
pub fn is_device_address(address: Ipv4Addr) -> bool {
    !(address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || address.is_broadcast()
        || u32::from(address) >= 0xF000_0000)
}

/// `AA-BB-CC-DD-EE-FF`, `aa:bb:…` or `aabbccddeeff` → `aa:bb:cc:dd:ee:ff`.
/// The all-zero and broadcast MAC addresses are no device's.
pub fn normalized_mac(text: &str) -> Option<String> {
    let hex: String = text
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    if hex == "000000000000" || hex == "ffffffffffff" {
        return None;
    }
    Some(
        hex.as_bytes()
            .chunks(2)
            .map(|pair| String::from_utf8_lossy(pair).into_owned())
            .collect::<Vec<_>>()
            .join(":"),
    )
}

/// The prefix length of a subnet mask, when it is a contiguous one.
pub fn prefix_of(mask: Ipv4Addr) -> Option<u8> {
    let bits = u32::from(mask);
    let ones = bits.leading_ones();
    (bits.checked_shl(ones).unwrap_or(0) == 0).then_some(ones as u8)
}

/// The subnet mask of a prefix length.
pub fn mask_of(prefix: u8) -> Ipv4Addr {
    let prefix = u32::from(prefix.min(32));
    Ipv4Addr::from(u32::MAX.checked_shl(32 - prefix).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_and_link_local_addresses_are_device_addresses() {
        for ok in [
            "192.0.0.64",
            "169.254.7.26",
            "192.168.1.64",
            "10.1.2.3",
            "8.8.8.8",
        ] {
            assert!(is_device_address(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "127.0.0.1",
            "239.255.255.250",
            "255.255.255.255",
            "240.0.0.1",
        ] {
            assert!(!is_device_address(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn mac_addresses_are_normalized_and_blank_ones_refused() {
        for text in [
            "BC-BA-C2-01-02-03",
            "bc:ba:c2:01:02:03",
            "bcbac2010203",
            "BCBA.C201.0203",
        ] {
            assert_eq!(
                normalized_mac(text).as_deref(),
                Some("bc:ba:c2:01:02:03"),
                "{text}"
            );
        }
        for bad in [
            "",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "bc:ba:c2:01:02",
            "zz:ba:c2:01:02:03",
        ] {
            assert_eq!(normalized_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn masks_and_prefixes_convert_both_ways() {
        assert_eq!(prefix_of(Ipv4Addr::new(255, 255, 255, 0)), Some(24));
        assert_eq!(prefix_of(Ipv4Addr::new(255, 255, 0, 0)), Some(16));
        assert_eq!(prefix_of(Ipv4Addr::new(255, 255, 255, 255)), Some(32));
        assert_eq!(prefix_of(Ipv4Addr::UNSPECIFIED), Some(0));
        assert_eq!(prefix_of(Ipv4Addr::new(255, 0, 255, 0)), None);
        assert_eq!(mask_of(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(mask_of(0), Ipv4Addr::UNSPECIFIED);
        assert_eq!(mask_of(32), Ipv4Addr::BROADCAST);
    }
}
