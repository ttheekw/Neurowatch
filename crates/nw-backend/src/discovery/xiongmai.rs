//! The Xiongmai discovery (XMeye / iCSee cameras and their many OEM brands):
//! how their own device manager lists cameras on the local network and gives
//! one a new address, also on another IP network of the same link.
//!
//! Every message is a 20-byte header and a JSON body, broadcast to UDP
//! 34569. A search is message 1530 with no body; each device broadcasts
//! message 1531 back to port 34569 with its `NetWork.NetCommon` settings:
//! MAC address, serial number, ports, firmware, and its address, mask and
//! gateway as little-endian hex (`0x6401A8C0` is 192.168.1.100). An address
//! change is message 1532 naming the device by MAC (`DvrMac`), with its new
//! settings, the user name and the password in the maker's 8-character
//! hash ([`sofia_hash`]); the device answers with message 1533. Ordinary UDP
//! sockets do all of it.
//!
//! The maker's protocol carries no DHCP switch in this message, so an
//! address change from NeuroWatch is always a fixed address.

use std::net::Ipv4Addr;

use md5::{Digest as _, Md5};
use serde_json::{Map, Value};

pub const XIONGMAI_PORT: u16 = 34569;
const HEADER_LEN: usize = 20;
pub const SEARCH: u16 = 1530;
pub const SEARCH_REPLY: u16 = 1531;
pub const SET_NETWORK: u16 = 1532;
pub const SET_NETWORK_REPLY: u16 = 1533;
/// The maker's "done" return code.
const RET_OK: u64 = 100;
/// Largest message read; real answers are under 2 KiB.
const MAX_REPLY_BYTES: usize = 16 * 1024;
/// Longest user name and password an address change carries.
const MAX_LOGIN_CHARS: usize = 64;

/// A Xiongmai device that answered a search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XmDevice {
    pub address: Option<Ipv4Addr>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    /// `aa:bb:cc:dd:ee:ff`.
    pub mac: Option<String>,
    pub serial: Option<String>,
    pub name: Option<String>,
    pub firmware: Option<String>,
    pub http_port: Option<u16>,
    /// The settings as the device sent them: an address change sends them
    /// back with only the address fields changed.
    pub settings: Map<String, Value>,
}

/// One message: header and body.
pub fn message(id: u16, body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    // The head flag; version, two reserved bytes, session id, sequence
    // number, total and current packet: all zero for a broadcast.
    out.push(0xFF);
    out.extend_from_slice(&[0u8; 13]);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// A search for every device on the link.
pub fn search() -> Vec<u8> {
    message(SEARCH, &[])
}

/// The message id and JSON body of a datagram, if it is one.
fn split(bytes: &[u8]) -> Option<(u16, Value)> {
    if bytes.len() > MAX_REPLY_BYTES || bytes.first() != Some(&0xFF) {
        return None;
    }
    let word = |at: usize| -> Option<[u8; 4]> { bytes.get(at..at + 4)?.try_into().ok() };
    let id = u16::from_le_bytes(bytes.get(14..16)?.try_into().ok()?);
    let declared = usize::try_from(u32::from_le_bytes(word(16)?)).unwrap_or(usize::MAX);
    let body = bytes.get(HEADER_LEN..)?;
    let body = body.get(..declared.min(body.len()))?;
    let end = body.iter().rposition(|b| *b == b'}').map(|i| i + 1)?;
    let json = serde_json::from_slice(body.get(..end)?).ok()?;
    Some((id, json))
}

/// `0x6401A8C0` → 192.168.1.100.
pub fn hex_address(text: &str) -> Option<Ipv4Addr> {
    let hex = text
        .trim()
        .strip_prefix("0x")
        .or_else(|| text.trim().strip_prefix("0X"))?;
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(value.to_le_bytes()))
}

/// 192.168.1.100 → `0x6401A8C0`.
pub fn to_hex(address: Ipv4Addr) -> String {
    format!("0x{:08X}", u32::from_le_bytes(address.octets()))
}

fn bounded(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn text_of<'a>(settings: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    settings
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// A device's answer to a search (message 1531). Our own search and
/// anything else are `None`.
pub fn parse_reply(bytes: &[u8]) -> Option<XmDevice> {
    let (id, json) = split(bytes)?;
    if id != SEARCH_REPLY {
        return None;
    }
    let settings = json.get("NetWork.NetCommon")?.as_object()?.clone();
    let address = text_of(&settings, "HostIP").and_then(hex_address)?;
    let port = |key: &str| {
        settings
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
    };
    Some(XmDevice {
        address: Some(address),
        subnet_mask: text_of(&settings, "Submask").and_then(hex_address),
        gateway: text_of(&settings, "GateWay")
            .and_then(hex_address)
            .filter(|g| !g.is_unspecified()),
        mac: text_of(&settings, "MAC")
            .map(|m| bounded(&m.replace('-', ":").to_ascii_lowercase(), 17)),
        serial: text_of(&settings, "SN").map(|s| bounded(s, 64)),
        name: text_of(&settings, "HostName").map(|n| bounded(n, 64)),
        firmware: text_of(&settings, "Version").map(|v| bounded(v, 64)),
        http_port: port("HttpPort"),
        settings,
    })
}

/// The maker's password hash: the MD5 of the password, each pair of its
/// bytes summed modulo 62 and written as a digit or a letter.
pub fn sofia_hash(password: &str) -> String {
    let digest = Md5::digest(password.as_bytes());
    digest
        .chunks(2)
        .map(|pair| {
            let byte = |i: usize| u32::from(pair.get(i).copied().unwrap_or(0));
            let n = (byte(0) + byte(1)) % 62;
            let c = match n {
                0..=9 => b'0' + n as u8,
                10..=35 => b'A' + (n - 10) as u8,
                _ => b'a' + (n - 36) as u8,
            };
            char::from(c)
        })
        .collect()
}

/// An address change for `device` (message 1532): its own settings with a
/// new address, mask and gateway, signed in as `username`.
pub fn set_network(
    device: &XmDevice,
    mac: &str,
    username: &str,
    password: &str,
    address: Ipv4Addr,
    mask: Ipv4Addr,
    gateway: Ipv4Addr,
) -> Vec<u8> {
    let mut settings = device.settings.clone();
    settings.insert("HostIP".into(), Value::String(to_hex(address)));
    settings.insert("Submask".into(), Value::String(to_hex(mask)));
    settings.insert("GateWay".into(), Value::String(to_hex(gateway)));
    settings.insert("MAC".into(), Value::String(mac.to_owned()));
    let username: String = username.chars().take(MAX_LOGIN_CHARS).collect();
    let password: String = password.chars().take(MAX_LOGIN_CHARS).collect();
    let body = serde_json::json!({
        "NetWork.NetCommon": settings,
        "Name": "NetWork.NetCommon",
        "SessionID": "0x00000000",
        "DvrMac": mac,
        "UserName": username,
        // Firmware reads one spelling or the other; both carry the hash.
        "PassWord": sofia_hash(&password),
        "Password": sofia_hash(&password),
        "EncryptType": "MD5",
    });
    let mut bytes = body.to_string().into_bytes();
    bytes.extend_from_slice(b"\n\0");
    message(SET_NETWORK, &bytes)
}

/// How a device answered an address change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetReply {
    Accepted,
    /// The user name or password was refused.
    Refused,
    /// The device locked the account after too many wrong passwords.
    Locked,
    /// Any other refusal, with the device's code.
    Failed(u64),
}

/// The answer to an address change (message 1533). An answer naming
/// another device's MAC is not ours.
pub fn parse_set_reply(bytes: &[u8], mac: &str) -> Option<SetReply> {
    let (id, json) = split(bytes)?;
    if id != SET_NETWORK_REPLY {
        return None;
    }
    let named = json
        .get("DvrMac")
        .or_else(|| json.get("MAC"))
        .and_then(Value::as_str)
        .map(|m| m.replace('-', ":").to_ascii_lowercase());
    if named.is_some_and(|named| named != mac.to_ascii_lowercase()) {
        return None;
    }
    let ret = json.get("Ret").and_then(Value::as_u64)?;
    Some(match ret {
        RET_OK => SetReply::Accepted,
        106 | 203 => SetReply::Refused,
        205 | 206 => SetReply::Locked,
        other => SetReply::Failed(other),
    })
}

/// A device's search answer as a test responder writes it.
#[cfg(test)]
pub(crate) fn reply_for_test(settings: &Value) -> Vec<u8> {
    let body = serde_json::json!({
        "NetWork.NetCommon": settings,
        "Ret": 100,
        "SessionID": "0x00000000",
    });
    let mut bytes = body.to_string().into_bytes();
    bytes.extend_from_slice(b"\n\0");
    message(SEARCH_REPLY, &bytes)
}

/// The body of a message, for test responders.
#[cfg(test)]
pub(crate) fn body_for_test(bytes: &[u8]) -> Option<(u16, Value)> {
    split(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> Value {
        json!({
            "HostIP": "0x4001A8C0",
            "Submask": "0x00FFFFFF",
            "GateWay": "0x0101A8C0",
            "MAC": "00:12:31:AB:CD:EF",
            "SN": "a1b2c3d4e5f60718",
            "HostName": "LocalHost",
            "TCPPort": 34567,
            "HttpPort": 80,
            "Version": "V5.00.R02.000529B4.10010.040600.0020000",
            "MonMode": "TCP"
        })
    }

    #[test]
    fn hex_addresses_are_little_endian() {
        assert_eq!(
            hex_address("0x6401A8C0"),
            Some(Ipv4Addr::new(192, 168, 1, 100))
        );
        assert_eq!(
            hex_address("0x00FFFFFF"),
            Some(Ipv4Addr::new(255, 255, 255, 0))
        );
        assert_eq!(hex_address("0x4000C0"), Some(Ipv4Addr::new(192, 0, 64, 0)));
        assert_eq!(hex_address("192.168.1.1"), None);
        assert_eq!(hex_address("0xZZ"), None);
        let address = Ipv4Addr::new(169, 254, 7, 26);
        assert_eq!(hex_address(&to_hex(address)), Some(address));
        assert_eq!(to_hex(Ipv4Addr::new(192, 168, 1, 100)), "0x6401A8C0");
    }

    #[test]
    fn a_search_is_the_bare_header_with_its_message_id() {
        let search = search();
        assert_eq!(search.len(), HEADER_LEN);
        assert_eq!(search[0], 0xFF);
        assert_eq!(u16::from_le_bytes([search[14], search[15]]), SEARCH);
        assert_eq!(&search[16..20], &[0, 0, 0, 0]);
        // Our own search, heard back on the port, is not a device.
        assert!(parse_reply(&search).is_none());
    }

    #[test]
    fn an_answer_lists_the_device_with_its_network_settings() {
        let found = parse_reply(&reply_for_test(&settings())).expect("device");
        assert_eq!(found.address, Some(Ipv4Addr::new(192, 168, 1, 64)));
        assert_eq!(found.subnet_mask, Some(Ipv4Addr::new(255, 255, 255, 0)));
        assert_eq!(found.gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(found.mac.as_deref(), Some("00:12:31:ab:cd:ef"));
        assert_eq!(found.serial.as_deref(), Some("a1b2c3d4e5f60718"));
        assert_eq!(found.http_port, Some(80));
        assert!(found.firmware.is_some_and(|f| f.starts_with("V5.00")));
    }

    #[test]
    fn other_datagrams_are_not_devices() {
        let mut wrong_id = reply_for_test(&settings());
        wrong_id[14..16].copy_from_slice(&SET_NETWORK_REPLY.to_le_bytes());
        assert!(parse_reply(&wrong_id).is_none());
        let mut no_head = reply_for_test(&settings());
        no_head[0] = 0;
        assert!(parse_reply(&no_head).is_none());
        let mut s = settings();
        s["HostIP"] = json!("nope");
        assert!(parse_reply(&reply_for_test(&s)).is_none());
        assert!(parse_reply(&[0xFF; 5]).is_none());
        assert!(parse_reply(&vec![0xFF; MAX_REPLY_BYTES + 1]).is_none());
    }

    #[test]
    fn the_password_hash_matches_the_makers_reference_values() {
        // The hash of the empty password, as every device with no password
        // set expects it, and its fixed length and alphabet for any other.
        assert_eq!(sofia_hash(""), "tlJwpbo6");
        assert_eq!(sofia_hash("admin"), "6QNMIQGe");
        for password in ["admin", "pä55-wörd", &"x".repeat(200)] {
            let hash = sofia_hash(password);
            assert_eq!(hash.len(), 8);
            assert!(hash.bytes().all(|b| b.is_ascii_alphanumeric()), "{hash}");
        }
        assert_ne!(sofia_hash("a"), sofia_hash("b"));
    }

    #[test]
    fn an_address_change_keeps_the_devices_settings_and_names_it_by_mac() {
        let device = parse_reply(&reply_for_test(&settings())).expect("device");
        let mac = "00:12:31:ab:cd:ef";
        let bytes = set_network(
            &device,
            mac,
            "admin",
            "",
            Ipv4Addr::new(192, 168, 50, 21),
            Ipv4Addr::new(255, 255, 255, 0),
            Ipv4Addr::new(192, 168, 50, 1),
        );
        let (id, json) = split(&bytes).expect("message");
        assert_eq!(id, SET_NETWORK);
        assert_eq!(json["DvrMac"], mac);
        assert_eq!(json["UserName"], "admin");
        assert_eq!(json["PassWord"], "tlJwpbo6");
        assert_eq!(json["Password"], "tlJwpbo6");
        let net = &json["NetWork.NetCommon"];
        assert_eq!(net["HostIP"], to_hex(Ipv4Addr::new(192, 168, 50, 21)));
        assert_eq!(net["Submask"], "0x00FFFFFF");
        assert_eq!(net["GateWay"], to_hex(Ipv4Addr::new(192, 168, 50, 1)));
        // Everything else as the device reported it.
        assert_eq!(net["TCPPort"], 34567);
        assert_eq!(net["SN"], "a1b2c3d4e5f60718");
        assert!(!String::from_utf8_lossy(&bytes).contains("\"admin\":"));
    }

    #[test]
    fn change_answers_say_what_the_device_did() {
        let answer = |ret: u64, mac: Option<&str>| {
            let mut body = json!({"Ret": ret, "SessionID": "0x0"});
            if let Some(mac) = mac {
                body["DvrMac"] = json!(mac);
            }
            message(SET_NETWORK_REPLY, body.to_string().as_bytes())
        };
        let mac = "00:12:31:ab:cd:ef";
        assert_eq!(
            parse_set_reply(&answer(100, None), mac),
            Some(SetReply::Accepted)
        );
        assert_eq!(
            parse_set_reply(&answer(100, Some("00:12:31:AB:CD:EF")), mac),
            Some(SetReply::Accepted)
        );
        assert_eq!(
            parse_set_reply(&answer(203, None), mac),
            Some(SetReply::Refused)
        );
        assert_eq!(
            parse_set_reply(&answer(106, None), mac),
            Some(SetReply::Refused)
        );
        assert_eq!(
            parse_set_reply(&answer(205, None), mac),
            Some(SetReply::Locked)
        );
        assert_eq!(
            parse_set_reply(&answer(101, None), mac),
            Some(SetReply::Failed(101))
        );
        assert_eq!(
            parse_set_reply(&answer(100, Some("00:00:00:00:00:01")), mac),
            None
        );
        assert_eq!(parse_set_reply(&search(), mac), None);
    }
}
