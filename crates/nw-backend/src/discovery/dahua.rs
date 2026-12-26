//! Dahua `DHDiscover`: the search Dahua's own tools (and those of its OEM
//! brands: Amcrest, Lorex IP, Imou) use to list their cameras and recorders
//! on the local network, also those not yet initialised or on another IP
//! network of the same link.
//!
//! A search is one datagram: a 32-byte `DHIP` header followed by a JSON
//! request, sent to the multicast group 239.255.255.251:37810 and to the
//! limited broadcast address on the same port. A device answers with the
//! same header and a `client.notifyDevInfo` JSON message, either to the
//! sender or to the group, so both are listened on. The JSON body without
//! the header gets no answer.
//!
//! Discovery only: NeuroWatch does not change a Dahua device's address (see
//! `super::ip_fix`), so nothing but the search is ever sent.

use std::net::Ipv4Addr;

pub const DAHUA_PORT: u16 = 37810;
pub const DAHUA_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 251);
/// The header every message starts with.
const HEADER_LEN: usize = 32;
const MAGIC: &[u8; 8] = b"\x20\x00\x00\x00DHIP";
/// Largest message read; real answers are 1 to 3 KiB.
const MAX_REPLY_BYTES: usize = 16 * 1024;

/// A Dahua device that answered a search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DahuaDevice {
    pub address: Option<Ipv4Addr>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub dhcp: Option<bool>,
    /// `aa:bb:cc:dd:ee:ff`.
    pub mac: Option<String>,
    pub serial: Option<String>,
    /// `DeviceType`, the model, e.g. `IPC-HDW2431T-AS-S2`.
    pub model: Option<String>,
    /// The brand the device names itself by (`Vendor`), when it does.
    pub vendor: Option<String>,
    pub firmware: Option<String>,
    pub http_port: Option<u16>,
    /// False for a device never initialised (its admin password not set):
    /// it answers nothing else until it is.
    pub initialized: Option<bool>,
}

/// The `DHIP` header of a message whose JSON body is `body_len` bytes.
fn header(body_len: usize) -> Vec<u8> {
    let len = u32::try_from(body_len).unwrap_or(u32::MAX).to_le_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + body_len);
    out.extend_from_slice(MAGIC);
    // Session id and request id (both zero), the body length, a reserved
    // word, the body length again and another reserved word.
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&len);
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&len);
    out.extend_from_slice(&[0u8; 4]);
    out
}

/// A search for every device on the link.
pub fn search() -> Vec<u8> {
    let body = br#"{"method":"DHDiscover.search","params":{"mac":"","uni":1}}"#;
    let mut out = header(body.len());
    out.extend_from_slice(body);
    out
}

fn bounded(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn text_of<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn address_of(value: &serde_json::Value, key: &str) -> Option<Ipv4Addr> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .and_then(|a| a.trim().parse::<Ipv4Addr>().ok())
}

/// The `Init` state: a bool, or Dahua's number (its low two bits: 1 not
/// initialised, 2 initialised, 0 a device without the step).
fn initialized_of(value: Option<&serde_json::Value>) -> Option<bool> {
    match value? {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => match n.as_u64()? & 3 {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// A device's answer (`client.notifyDevInfo`). Our own search, and anything
/// without the header, a device address or the method, are `None`.
pub fn parse_reply(bytes: &[u8]) -> Option<DahuaDevice> {
    if bytes.len() > MAX_REPLY_BYTES || bytes.len() <= HEADER_LEN {
        return None;
    }
    if bytes.get(4..8)? != b"DHIP" {
        return None;
    }
    let body = bytes.get(HEADER_LEN..)?;
    // Some firmware ends the body with NULs or a newline.
    let end = body
        .iter()
        .rposition(|b| *b == b'}')
        .map_or(body.len(), |i| i + 1);
    let json: serde_json::Value = serde_json::from_slice(body.get(..end)?).ok()?;
    if json.get("method").and_then(serde_json::Value::as_str) != Some("client.notifyDevInfo") {
        return None;
    }
    let info = json.get("params")?.get("deviceInfo")?;
    let ipv4 = info.get("IPv4Address");
    let address = ipv4.and_then(|v| address_of(v, "IPAddress"))?;
    Some(DahuaDevice {
        address: Some(address),
        subnet_mask: ipv4.and_then(|v| address_of(v, "SubnetMask")),
        gateway: ipv4
            .and_then(|v| address_of(v, "DefaultGateway"))
            .filter(|g| !g.is_unspecified()),
        dhcp: ipv4
            .and_then(|v| v.get("DhcpEnable"))
            .and_then(serde_json::Value::as_bool),
        mac: text_of(info, &["mac", "MAC"])
            .map(|m| bounded(&m.replace('-', ":").to_ascii_lowercase(), 17)),
        serial: text_of(info, &["SerialNo"]).map(|s| bounded(s, 64)),
        model: text_of(info, &["DeviceType", "DeviceClass"]).map(|m| bounded(m, 64)),
        vendor: text_of(info, &["Vendor"]).map(|v| bounded(v, 32)),
        firmware: text_of(info, &["Version"]).map(|f| bounded(f, 64)),
        http_port: info
            .get("HttpPort")
            .and_then(serde_json::Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0),
        initialized: initialized_of(info.get("Init")),
    })
}

/// A device's answer as a test responder writes it.
#[cfg(test)]
pub(crate) fn reply_for_test(device: &serde_json::Value) -> Vec<u8> {
    let body = serde_json::json!({
        "mac": device["mac"],
        "method": "client.notifyDevInfo",
        "params": {"deviceInfo": device},
    })
    .to_string();
    let mut out = header(body.len());
    out.extend_from_slice(body.as_bytes());
    out.extend_from_slice(b"\n\0");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn device() -> serde_json::Value {
        json!({
            "DeviceType": "IPC-HDW2431T-AS-S2",
            "SerialNo": "6J0ABCDEF123456",
            "Version": "2.800.0000000.25.R",
            "Vendor": "Amcrest",
            "HttpPort": 80,
            "Init": 2,
            "mac": "3C-EF-8C-01-02-03",
            "IPv4Address": {
                "IPAddress": "192.168.1.108",
                "SubnetMask": "255.255.255.0",
                "DefaultGateway": "192.168.1.1",
                "DhcpEnable": false
            }
        })
    }

    #[test]
    fn a_search_has_the_dhip_header_and_the_json_request() {
        let message = search();
        assert_eq!(header(0).len(), HEADER_LEN);
        assert_eq!(&message[..8], MAGIC);
        let body = &message[HEADER_LEN..];
        let len = u32::try_from(body.len()).unwrap().to_le_bytes();
        assert_eq!(&message[16..20], &len);
        assert_eq!(&message[24..28], &len);
        assert_eq!(&message[8..16], &[0u8; 8], "session and request ids");
        let json: serde_json::Value = serde_json::from_slice(body).expect("json");
        assert_eq!(json["method"], "DHDiscover.search");
        // Our own search, heard back on the group port, is not a device.
        assert!(parse_reply(&message).is_none());
    }

    #[test]
    fn an_answer_lists_the_device_with_its_network_settings() {
        let found = parse_reply(&reply_for_test(&device())).expect("device");
        assert_eq!(found.address, Some(Ipv4Addr::new(192, 168, 1, 108)));
        assert_eq!(found.subnet_mask, Some(Ipv4Addr::new(255, 255, 255, 0)));
        assert_eq!(found.gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(found.dhcp, Some(false));
        assert_eq!(found.mac.as_deref(), Some("3c:ef:8c:01:02:03"));
        assert_eq!(found.serial.as_deref(), Some("6J0ABCDEF123456"));
        assert_eq!(found.model.as_deref(), Some("IPC-HDW2431T-AS-S2"));
        assert_eq!(found.vendor.as_deref(), Some("Amcrest"));
        assert_eq!(found.firmware.as_deref(), Some("2.800.0000000.25.R"));
        assert_eq!(found.http_port, Some(80));
        assert_eq!(found.initialized, Some(true));
    }

    #[test]
    fn the_init_state_says_whether_the_device_was_initialised() {
        for (init, expected) in [
            (json!(1), Some(false)),
            (json!(2), Some(true)),
            (json!(0), None),
            (json!(true), Some(true)),
            (json!(false), Some(false)),
            (json!("x"), None),
        ] {
            let mut d = device();
            d["Init"] = init.clone();
            let found = parse_reply(&reply_for_test(&d)).expect("device");
            assert_eq!(found.initialized, expected, "{init}");
        }
    }

    #[test]
    fn link_local_and_factory_addresses_are_kept_as_reported() {
        let mut d = device();
        d["IPv4Address"]["IPAddress"] = json!("169.254.7.26");
        d["IPv4Address"]["DefaultGateway"] = json!("0.0.0.0");
        let found = parse_reply(&reply_for_test(&d)).expect("device");
        assert_eq!(found.address, Some(Ipv4Addr::new(169, 254, 7, 26)));
        assert_eq!(found.gateway, None);
    }

    #[test]
    fn other_datagrams_are_not_devices() {
        // No header, the wrong magic, no address, another method, too long.
        let plain = br#"{"method":"client.notifyDevInfo","params":{"deviceInfo":{}}}"#;
        assert!(parse_reply(plain).is_none());
        let mut wrong = reply_for_test(&device());
        wrong[4] = b'X';
        assert!(parse_reply(&wrong).is_none());
        let mut d = device();
        d["IPv4Address"] = json!({});
        assert!(parse_reply(&reply_for_test(&d)).is_none());
        let other = {
            let body = br#"{"method":"other","params":{"deviceInfo":{"IPv4Address":{"IPAddress":"10.0.0.1"}}}}"#;
            let mut m = header(body.len());
            m.extend_from_slice(body);
            m
        };
        assert!(parse_reply(&other).is_none());
        assert!(parse_reply(&vec![b' '; MAX_REPLY_BYTES + 1]).is_none());
        assert!(parse_reply(b"\x20\x00\x00\x00DHIP").is_none());
    }
}
