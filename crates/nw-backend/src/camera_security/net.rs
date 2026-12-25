//! Whether a camera's address is reachable from the public internet.
//!
//! Only the configured address is read (and, for a host name, its cached DNS
//! answer): no connection is made to the camera and no port is probed.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Where a camera's configured host is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostClass {
    /// No network host (a USB camera, a local file).
    NoHost,
    /// Private, loopback, link-local, unique-local, shared (CGNAT) or a
    /// reserved range: not routed on the public internet.
    Private,
    /// A host name not looked up yet (or that did not resolve).
    Unknown,
    /// A public internet address.
    Public,
}

impl HostClass {
    fn rank(self) -> u8 {
        match self {
            Self::NoHost => 0,
            Self::Private => 1,
            Self::Unknown => 2,
            Self::Public => 3,
        }
    }

    /// The more exposed of two classes.
    pub(crate) fn worst(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// Whether `ip` is a public internet address.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_v4(mapped);
    }
    let [first, second, ..] = ip.segments();
    // Global unicast is 2000::/3; within it, the special and documentation
    // ranges are not reachable either.
    (first & 0xe000) == 0x2000
        && !(first == 0x2001 && second <= 0x01ff)
        && !(first == 0x2001 && second == 0x0db8)
        && !(first == 0x2001 && second == 0x0002)
        && (first & 0xfff0) != 0x3ff0
}

/// A host name that only means something on the local network (mDNS, a
/// home router's names, a bare name).
pub(crate) fn is_local_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || !host.contains('.')
        || [".local", ".lan", ".internal", ".home.arpa", ".localdomain"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

/// The class of `host` without looking anything up: an IP address or a
/// local-only name is known; any other name is [`HostClass::Unknown`].
pub(crate) fn classify_literal(host: &str) -> HostClass {
    let bare = host.trim_matches(['[', ']']);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return if is_public(ip) {
            HostClass::Public
        } else {
            HostClass::Private
        };
    }
    if is_local_name(bare) {
        HostClass::Private
    } else {
        HostClass::Unknown
    }
}

/// The class of a host name from its DNS answer: public if any address is.
pub(crate) fn classify_resolved(addresses: &[IpAddr]) -> HostClass {
    if addresses.is_empty() {
        HostClass::Unknown
    } else if addresses.iter().any(|ip| is_public(*ip)) {
        HostClass::Public
    } else {
        HostClass::Private
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn private_and_reserved_addresses_are_not_public() {
        for private in [
            "10.0.0.5",
            "172.16.4.4",
            "192.168.1.64",
            "127.0.0.1",
            "169.254.10.10",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.2.20",
            "198.51.100.1",
            "203.0.113.9",
            "198.18.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "fc00::5",
            "2001:db8::1",
            "::ffff:192.168.1.1",
            "::",
        ] {
            assert!(!is_public(ip(private)), "{private}");
        }
    }

    #[test]
    fn internet_addresses_are_public() {
        for public in [
            "8.8.8.8",
            "81.2.69.160",
            "100.128.0.1",
            "172.32.0.1",
            "2a00:1450:4001::1",
            "::ffff:8.8.4.4",
        ] {
            assert!(is_public(ip(public)), "{public}");
        }
    }

    #[test]
    fn hosts_are_classified_without_a_lookup_when_possible() {
        assert_eq!(classify_literal("192.168.1.64"), HostClass::Private);
        assert_eq!(classify_literal("[fd00::7]"), HostClass::Private);
        assert_eq!(classify_literal("81.2.69.160"), HostClass::Public);
        assert_eq!(classify_literal("camera.local"), HostClass::Private);
        assert_eq!(classify_literal("frontdoor"), HostClass::Private);
        assert_eq!(classify_literal("localhost"), HostClass::Private);
        assert_eq!(classify_literal("cam.home.arpa."), HostClass::Private);
        assert_eq!(classify_literal("cam.example.com"), HostClass::Unknown);
    }

    #[test]
    fn a_resolved_name_is_public_if_any_address_is() {
        assert_eq!(classify_resolved(&[]), HostClass::Unknown);
        assert_eq!(classify_resolved(&[ip("10.1.1.1")]), HostClass::Private);
        assert_eq!(
            classify_resolved(&[ip("10.1.1.1"), ip("81.2.69.160")]),
            HostClass::Public
        );
        assert_eq!(
            HostClass::Private.worst(HostClass::Unknown),
            HostClass::Unknown
        );
        assert_eq!(
            HostClass::Public.worst(HostClass::NoHost),
            HostClass::Public
        );
    }
}
