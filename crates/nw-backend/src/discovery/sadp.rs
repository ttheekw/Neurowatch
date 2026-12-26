//! Hikvision SADP: the inquiry Hikvision's own tools use to list their
//! cameras and recorders on the local network, also those with ONVIF turned
//! off (the factory setting of many models), not yet activated, or on
//! another IP network than the recorder (factory `192.0.0.64`, link-local
//! `169.254.x.x`, another private network).
//!
//! An inquiry is one small XML datagram to 239.255.255.250:37020, sent to
//! the limited broadcast address too where multicast is filtered; devices
//! answer with a `<ProbeMatch>` either to the sender or to the group, so a
//! device on another IP network of the same link is heard too. Ordinary UDP
//! sockets do all of it: no administrator rights or capture driver.
//!
//! An `update` (the address change of `super::ip_fix`) goes the same way,
//! addressed to one device by its MAC address inside the XML, with its admin
//! password; the device answers with a `<ProbeMatch>` whose `Types` is
//! `update` and whose `Result` says whether it took the change. Nothing is
//! sent but on an operator's confirmed request.

use std::net::Ipv4Addr;

pub const SADP_PORT: u16 = 37020;
pub const SADP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
/// Longest password an `update` carries (Hikvision allows 16).
pub const MAX_PASSWORD_CHARS: usize = 64;
/// Largest reply read; real ones are about 2 KiB.
const MAX_REPLY_BYTES: usize = 16 * 1024;

/// A Hikvision device that answered an inquiry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SadpDevice {
    pub address: Option<Ipv4Addr>,
    /// `DeviceDescription`, the model, e.g. `DS-2CD2143G2-I`.
    pub model: Option<String>,
    pub serial: Option<String>,
    /// `aa:bb:cc:dd:ee:ff`.
    pub mac: Option<String>,
    pub http_port: Option<u16>,
    /// The port Hikvision's own software uses (8000 unless changed).
    pub command_port: Option<u16>,
    pub firmware: Option<String>,
    /// False for a device whose admin password was never set: it answers
    /// nothing else until it is activated.
    pub activated: Option<bool>,
    pub subnet_mask: Option<Ipv4Addr>,
    pub gateway: Option<Ipv4Addr>,
    pub dhcp: Option<bool>,
}

/// An inquiry: `uuid` is upper-case, as Hikvision's tools send it.
pub fn inquiry(uuid: &str) -> String {
    inquiry_of(uuid, "inquiry")
}

/// The newer form of the inquiry some devices answer instead.
pub fn inquiry_v32(uuid: &str) -> String {
    inquiry_of(uuid, "inquiry_v32")
}

fn inquiry_of(uuid: &str, types: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Probe><Uuid>{uuid}</Uuid><Types>{types}</Types></Probe>"#
    )
}

/// What an `update` sets: a fixed address, or DHCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewAddress {
    Static {
        address: Ipv4Addr,
        mask: Ipv4Addr,
        gateway: Ipv4Addr,
    },
    Dhcp,
}

/// XML text: `&`, `<`, `>`, quotes escaped.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// `aa:bb:cc:dd:ee:ff` as SADP writes it: `aa-bb-cc-dd-ee-ff`.
pub fn wire_mac(mac: &str) -> String {
    mac.replace(':', "-").to_ascii_lowercase()
}

/// An `update` for the device with `mac`: its new address (or DHCP), with
/// its admin password. `current` keeps the ports and address it already has
/// where DHCP leaves them unchanged.
pub fn update(
    uuid: &str,
    mac: &str,
    password: &str,
    new: NewAddress,
    current: &SadpDevice,
) -> String {
    let (address, mask, gateway, dhcp) = match new {
        NewAddress::Static {
            address,
            mask,
            gateway,
        } => (address, mask, gateway, false),
        NewAddress::Dhcp => (
            current.address.unwrap_or(Ipv4Addr::UNSPECIFIED),
            current
                .subnet_mask
                .unwrap_or(Ipv4Addr::new(255, 255, 255, 0)),
            current.gateway.unwrap_or(Ipv4Addr::UNSPECIFIED),
            true,
        ),
    };
    let password: String = password.chars().take(MAX_PASSWORD_CHARS).collect();
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="utf-8"?><Probe><Uuid>{uuid}</Uuid>"#,
            "<MAC>{mac}</MAC><Types>update</Types><PWErrorParse>true</PWErrorParse>",
            "<Password>{password}</Password><IPv4Address>{address}</IPv4Address>",
            "<CommandPort>{command}</CommandPort><IPv4SubnetMask>{mask}</IPv4SubnetMask>",
            "<IPv4Gateway>{gateway}</IPv4Gateway><IPv6Address>::</IPv6Address>",
            "<IPv6Gateway>::</IPv6Gateway><IPv6MaskLen>64</IPv6MaskLen>",
            "<DHCP>{dhcp}</DHCP><HttpPort>{http}</HttpPort></Probe>"
        ),
        uuid = escaped(uuid),
        mac = escaped(&wire_mac(mac)),
        password = escaped(&password),
        address = address,
        command = current.command_port.unwrap_or(8000),
        mask = mask,
        gateway = gateway,
        dhcp = dhcp,
        http = current.http_port.unwrap_or(80),
    )
}

/// How a device answered an `update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateReply {
    Accepted,
    /// The password was wrong (or the device refused it).
    Refused,
    /// Any other refusal, with the device's own word for it.
    Failed(String),
}

/// The answer to an `update` from the device with `mac`; other datagrams
/// (inquiry answers, other devices' answers, our own request) are `None`.
pub fn parse_update_reply(bytes: &[u8], mac: &str) -> Option<UpdateReply> {
    if bytes.len() > MAX_REPLY_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let doc = roxmltree::Document::parse(text).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "ProbeMatch" {
        return None;
    }
    let field = |tag: &str| {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(tag))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    if !field("Types").is_some_and(|t| t.eq_ignore_ascii_case("update")) {
        return None;
    }
    let from = field("MAC").map(|m| m.replace('-', ":").to_ascii_lowercase())?;
    if from != mac.replace('-', ":").to_ascii_lowercase() {
        return None;
    }
    let result = field("Result").unwrap_or_default().to_ascii_lowercase();
    Some(match result.as_str() {
        "success" | "succeed" | "ok" | "true" => UpdateReply::Accepted,
        _ if field("PasswordError").is_some_and(|p| p.eq_ignore_ascii_case("true"))
            || result.contains("password")
            || result == "denied" =>
        {
            UpdateReply::Refused
        }
        // Older firmware says only "failed" for a wrong password.
        "failed" | "fail" | "false" => UpdateReply::Refused,
        _ => UpdateReply::Failed(bounded(&result, 32)),
    })
}

/// A random upper-case UUID for an inquiry.
pub fn new_uuid() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn bounded(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// A `<ProbeMatch>` reply. Our own inquiries (and anything else) are `None`.
pub fn parse_reply(bytes: &[u8]) -> Option<SadpDevice> {
    if bytes.len() > MAX_REPLY_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let doc = roxmltree::Document::parse(text).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "ProbeMatch" {
        return None;
    }
    let field = |tag: &str| {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(tag))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    let address = field("IPv4Address").and_then(|a| a.parse::<Ipv4Addr>().ok());
    address?;
    Some(SadpDevice {
        address,
        model: field("DeviceDescription")
            .or_else(|| field("DeviceType"))
            .map(|m| bounded(m, 64)),
        serial: field("DeviceSN").map(|s| bounded(s, 64)),
        mac: field("MAC").map(|m| bounded(&m.replace('-', ":").to_ascii_lowercase(), 17)),
        http_port: field("HttpPort")
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p > 0),
        command_port: field("CommandPort")
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p > 0),
        firmware: field("SoftwareVersion").map(|f| bounded(f, 64)),
        activated: field("Activated").and_then(flag),
        subnet_mask: field("IPv4SubnetMask").and_then(|m| m.parse::<Ipv4Addr>().ok()),
        gateway: field("IPv4Gateway")
            .and_then(|g| g.parse::<Ipv4Addr>().ok())
            .filter(|g| !g.is_unspecified()),
        dhcp: field("DHCP").and_then(flag),
    })
}

fn flag(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// A socket on `port` of every address that receives the replies devices
/// send to the group, joined on `iface`. Hikvision's own tools may hold the
/// port too, so it is shared.
pub fn listener(iface: Ipv4Addr, port: u16) -> std::io::Result<tokio::net::UdpSocket> {
    super::link::listener(Some(SADP_GROUP), iface, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ProbeMatch>
<Uuid>6F3A2C1B-0000-4000-8000-000000000001</Uuid>
<Types>inquiry</Types>
<DeviceType>139913</DeviceType>
<DeviceDescription>DS-2CD2143G2-I</DeviceDescription>
<DeviceSN>DS-2CD2143G2-I20220101AAWRJ12345678</DeviceSN>
<CommandPort>8000</CommandPort>
<HttpPort>80</HttpPort>
<MAC>bc-ba-c2-01-02-03</MAC>
<IPv4Address>192.168.1.64</IPv4Address>
<IPv4SubnetMask>255.255.255.0</IPv4SubnetMask>
<IPv4Gateway>192.168.1.1</IPv4Gateway>
<DHCP>false</DHCP>
<SoftwareVersion>V5.7.3build 220112</SoftwareVersion>
<Activated>false</Activated>
</ProbeMatch>"#;

    #[test]
    fn a_probe_match_lists_the_device() {
        let device = parse_reply(REPLY.as_bytes()).expect("device");
        assert_eq!(device.address, Some(Ipv4Addr::new(192, 168, 1, 64)));
        assert_eq!(device.model.as_deref(), Some("DS-2CD2143G2-I"));
        assert_eq!(
            device.serial.as_deref(),
            Some("DS-2CD2143G2-I20220101AAWRJ12345678")
        );
        assert_eq!(device.mac.as_deref(), Some("bc:ba:c2:01:02:03"));
        assert_eq!(device.http_port, Some(80));
        assert_eq!(device.firmware.as_deref(), Some("V5.7.3build 220112"));
        assert_eq!(device.activated, Some(false));
        assert_eq!(device.subnet_mask, Some(Ipv4Addr::new(255, 255, 255, 0)));
        assert_eq!(device.gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(device.dhcp, Some(false));
    }

    #[test]
    fn factory_and_link_local_addresses_are_read_as_they_are() {
        for (address, mask) in [
            ("192.0.0.64", "255.255.255.0"),
            ("169.254.12.34", "255.255.0.0"),
        ] {
            let reply = REPLY
                .replace("192.168.1.64", address)
                .replace(
                    "<IPv4SubnetMask>255.255.255.0",
                    &format!("<IPv4SubnetMask>{mask}"),
                )
                .replace("<IPv4Gateway>192.168.1.1", "<IPv4Gateway>0.0.0.0")
                .replace("<DHCP>false", "<DHCP>true");
            let device = parse_reply(reply.as_bytes()).expect("device");
            assert_eq!(device.address, address.parse().ok());
            assert_eq!(device.subnet_mask, mask.parse().ok());
            assert_eq!(device.gateway, None, "0.0.0.0 is no gateway");
            assert_eq!(device.dhcp, Some(true));
        }
    }

    #[test]
    fn an_update_names_the_device_by_mac_and_carries_the_new_address() {
        let device = parse_reply(REPLY.as_bytes()).expect("device");
        let new = NewAddress::Static {
            address: Ipv4Addr::new(192, 168, 50, 20),
            mask: Ipv4Addr::new(255, 255, 255, 0),
            gateway: Ipv4Addr::new(192, 168, 50, 1),
        };
        let text = update("U-1", "bc:ba:c2:01:02:03", "p<&>w", new, &device);
        let doc = roxmltree::Document::parse(&text).expect("well-formed XML");
        let field = |tag: &str| {
            doc.root_element()
                .children()
                .find(|n| n.tag_name().name() == tag)
                .and_then(|n| n.text())
                .map(str::to_owned)
        };
        assert_eq!(field("Types").as_deref(), Some("update"));
        assert_eq!(field("MAC").as_deref(), Some("bc-ba-c2-01-02-03"));
        assert_eq!(
            field("Password").as_deref(),
            Some("p<&>w"),
            "escaped, then read back"
        );
        assert_eq!(field("IPv4Address").as_deref(), Some("192.168.50.20"));
        assert_eq!(field("IPv4SubnetMask").as_deref(), Some("255.255.255.0"));
        assert_eq!(field("IPv4Gateway").as_deref(), Some("192.168.50.1"));
        assert_eq!(field("DHCP").as_deref(), Some("false"));
        assert_eq!(field("HttpPort").as_deref(), Some("80"));
        // The ports the camera already has are sent back unchanged.
        assert_eq!(field("CommandPort").as_deref(), Some("8000"));
        let own = SadpDevice {
            command_port: Some(8100),
            http_port: Some(81),
            ..device.clone()
        };
        let kept = update("U-1", "bc:ba:c2:01:02:03", "pw", new, &own);
        assert!(kept.contains("<CommandPort>8100</CommandPort>"), "{kept}");
        assert!(kept.contains("<HttpPort>81</HttpPort>"), "{kept}");
        // An update is not a device answer.
        assert!(parse_reply(text.as_bytes()).is_none());

        let dhcp = update("U-2", "bc:ba:c2:01:02:03", "pw", NewAddress::Dhcp, &device);
        assert!(dhcp.contains("<DHCP>true</DHCP>"), "{dhcp}");
        assert!(
            dhcp.contains("<IPv4Address>192.168.1.64</IPv4Address>"),
            "{dhcp}"
        );
    }

    #[test]
    fn update_answers_are_read_only_from_the_device_asked() {
        let answer = |mac: &str, result: &str| {
            format!(
                "<ProbeMatch><Uuid>U</Uuid><MAC>{mac}</MAC><Types>update</Types><Result>{result}</Result></ProbeMatch>"
            )
        };
        let mac = "bc:ba:c2:01:02:03";
        assert_eq!(
            parse_update_reply(answer("bc-ba-c2-01-02-03", "success").as_bytes(), mac),
            Some(UpdateReply::Accepted)
        );
        assert_eq!(
            parse_update_reply(answer("BC-BA-C2-01-02-03", "failed").as_bytes(), mac),
            Some(UpdateReply::Refused)
        );
        assert_eq!(
            parse_update_reply(answer("bc-ba-c2-01-02-03", "busy").as_bytes(), mac),
            Some(UpdateReply::Failed("busy".into()))
        );
        // Another device's answer, an inquiry answer, garbage: not ours.
        assert_eq!(
            parse_update_reply(answer("bc-ba-c2-09-09-09", "success").as_bytes(), mac),
            None
        );
        assert_eq!(parse_update_reply(REPLY.as_bytes(), mac), None);
        assert_eq!(parse_update_reply(b"\xff", mac), None);
    }

    #[test]
    fn inquiries_and_other_datagrams_are_not_devices() {
        let uuid = new_uuid();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid, uuid.to_ascii_uppercase());
        assert!(parse_reply(inquiry(&uuid).as_bytes()).is_none());
        assert!(parse_reply(inquiry_v32(&uuid).as_bytes()).is_none());
        assert!(inquiry_v32(&uuid).contains("<Types>inquiry_v32</Types>"));
        assert!(parse_reply(b"<ProbeMatch><DeviceSN>x</DeviceSN></ProbeMatch>").is_none());
        assert!(parse_reply(b"\xff\xfe").is_none());
        assert!(parse_reply(&vec![b' '; MAX_REPLY_BYTES + 1]).is_none());
    }
}
