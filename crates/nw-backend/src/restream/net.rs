//! The address other devices on the LAN reach NeuroWatch at: the primary
//! non-loopback IPv4 address, or the host chosen in the settings.

use std::net::{IpAddr, Ipv4Addr};

use nw_core::camera_discovery::DiscoveryInterface;

use super::config::RestreamConfig;

/// An address outside every LAN, used only to ask the system which local
/// address its default route leaves from. Nothing is sent to it.
const ROUTE_PROBE: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));

/// This computer's LAN IPv4 address: the one the default route leaves
/// from, else the primary LAN interface's, else `127.0.0.1`.
pub fn lan_ipv4() -> Ipv4Addr {
    let probe = crate::onvif_events::push::local_address_towards(ROUTE_PROBE);
    pick(probe, &crate::discovery::net::interfaces())
}

/// The host put in the addresses shown to users: the settings'
/// `advertise_host` when set, else [`lan_ipv4`]. An IPv6 address comes in
/// brackets.
pub fn advertised_host(config: &RestreamConfig) -> String {
    match config
        .advertise_host
        .as_deref()
        .map(str::trim)
        .filter(|host| !host.is_empty())
    {
        Some(host) => bracketed(host),
        None => lan_ipv4().to_string(),
    }
}

/// `host` as it goes into a URL: an IPv6 address in brackets.
pub fn bracketed(host: &str) -> String {
    if !host.starts_with('[') && host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// Whether `address` can be reached by other devices: not loopback,
/// unspecified, link-local, multicast or broadcast.
fn reachable(address: Ipv4Addr) -> bool {
    !(address.is_loopback()
        || address.is_unspecified()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast())
}

/// The LAN address from the route probe's answer and the interfaces a
/// camera search may use (VPN and container interfaces already left out).
///
/// The probe wins when it is a reachable IPv4 address on one of those
/// interfaces, or when there are none to compare with. A probe on another
/// interface (a VPN tunnel holding the default route) gives way to the
/// primary LAN interface.
fn pick(probe: Option<IpAddr>, interfaces: &[DiscoveryInterface]) -> Ipv4Addr {
    let lan: Vec<(Ipv4Addr, bool)> = interfaces
        .iter()
        .filter_map(|iface| {
            iface
                .address
                .parse::<Ipv4Addr>()
                .ok()
                .filter(|address| reachable(*address))
                .map(|address| (address, iface.primary))
        })
        .collect();
    if let Some(IpAddr::V4(address)) = probe {
        if reachable(address) && (lan.is_empty() || lan.iter().any(|(a, _)| *a == address)) {
            return address;
        }
    }
    lan.iter()
        .find(|(_, primary)| *primary)
        .or_else(|| lan.first())
        .map_or(Ipv4Addr::LOCALHOST, |(address, _)| *address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, address: &str, primary: bool) -> DiscoveryInterface {
        DiscoveryInterface {
            id: name.into(),
            name: name.into(),
            address: address.into(),
            prefix: 24,
            cidr: String::new(),
            primary,
        }
    }

    fn v4(text: &str) -> Option<IpAddr> {
        Some(IpAddr::V4(text.parse().unwrap()))
    }

    #[test]
    fn the_route_probe_wins_when_it_is_a_lan_interface() {
        let lan = [
            iface("eth1", "10.0.0.5", false),
            iface("eth0", "192.168.1.20", true),
        ];
        assert_eq!(pick(v4("10.0.0.5"), &lan), Ipv4Addr::new(10, 0, 0, 5));
        assert_eq!(
            pick(v4("192.168.1.20"), &lan),
            Ipv4Addr::new(192, 168, 1, 20)
        );
        // Nothing to compare with: the probe as it is.
        assert_eq!(pick(v4("203.0.113.7"), &[]), Ipv4Addr::new(203, 0, 113, 7));
    }

    #[test]
    fn loopback_unspecified_vpn_and_ipv6_probes_give_way_to_the_primary_interface() {
        let lan = [
            iface("eth1", "10.0.0.5", false),
            iface("eth0", "192.168.1.20", true),
        ];
        let primary = Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(pick(v4("127.0.0.1"), &lan), primary);
        assert_eq!(pick(v4("0.0.0.0"), &lan), primary);
        assert_eq!(pick(v4("169.254.3.4"), &lan), primary);
        // A VPN tunnel holding the default route.
        assert_eq!(pick(v4("100.64.0.9"), &lan), primary);
        assert_eq!(pick(Some("fd00::1".parse().unwrap()), &lan), primary);
        assert_eq!(pick(None, &lan), primary);
        // No primary flag: the first one.
        let unflagged = [iface("eth1", "10.0.0.5", false)];
        assert_eq!(pick(None, &unflagged), Ipv4Addr::new(10, 0, 0, 5));
    }

    #[test]
    fn with_nothing_usable_it_is_loopback() {
        assert_eq!(pick(None, &[]), Ipv4Addr::LOCALHOST);
        assert_eq!(pick(v4("127.0.0.1"), &[]), Ipv4Addr::LOCALHOST);
        assert_eq!(
            pick(None, &[iface("eth0", "not an address", true)]),
            Ipv4Addr::LOCALHOST
        );
    }

    #[test]
    fn the_detected_address_is_never_loopback_when_a_lan_exists() {
        let address = lan_ipv4();
        if !crate::discovery::net::interfaces().is_empty() {
            assert!(!address.is_loopback(), "{address}");
        }
        assert!(!address.is_unspecified());
    }

    #[test]
    fn the_advertised_host_wins_when_set() {
        let mut config = RestreamConfig {
            advertise_host: Some(" nvr.local ".into()),
            ..RestreamConfig::default()
        };
        assert_eq!(advertised_host(&config), "nvr.local");
        config.advertise_host = Some("fd00::5".into());
        assert_eq!(advertised_host(&config), "[fd00::5]");
        config.advertise_host = Some("[fd00::5]".into());
        assert_eq!(advertised_host(&config), "[fd00::5]");
        config.advertise_host = Some("  ".into());
        assert_eq!(advertised_host(&config), lan_ipv4().to_string());
        config.advertise_host = None;
        assert_eq!(advertised_host(&config), lan_ipv4().to_string());
    }
}
