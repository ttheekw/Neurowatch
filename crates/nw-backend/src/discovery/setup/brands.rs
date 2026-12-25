//! Which maker a camera is from, for brand-aware help and for offering to
//! turn its RTSP and ONVIF on.
//!
//! The maker comes from what the camera says about itself (its ONVIF
//! manufacturer, its RTSP `Server` header, a SADP model), else from a short
//! look at its other ports when no RTSP port answered: a Reolink JSON API
//! that answers without a password, EZVIZ's command port 8000 with no RTSP
//! and no web page, or Tapo's ONVIF port 2020. That look sends no credentials,
//! asks only the camera's own address, and is bounded in time; it fails closed
//! (nothing identified) on any error.
//!
//! The ids here are the keys of the desktop's brand help
//! (`ui/neurowatch/models/camera_brands.py`), which holds the wording.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::common::Limits;
use super::reolink;

/// What NeuroWatch can turn on for a maker with the camera's local sign-in.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SetupKind {
    /// The camera's HTTP(S) JSON API (`SetNetPort`): RTSP and ONVIF.
    Reolink,
    /// The command port 8000 (`servicesSwitch`): RTSP.
    Ezviz,
}

impl SetupKind {
    pub fn id(self) -> &'static str {
        match self {
            SetupKind::Reolink => "reolink",
            SetupKind::Ezviz => "ezviz",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SetupKind::Reolink => "Reolink",
            SetupKind::Ezviz => "EZVIZ",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "reolink" => Some(SetupKind::Reolink),
            "ezviz" => Some(SetupKind::Ezviz),
            _ => None,
        }
    }
}

/// One maker (or product line) the desktop has help for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Brand {
    pub id: &'static str,
    pub label: &'static str,
    /// Lower-case words that name it in a manufacturer, model, `Server`
    /// header or SADP reply. Earlier brands win, so product lines come
    /// before the maker that also builds them.
    pub words: &'static [&'static str],
    pub setup: Option<SetupKind>,
}

const fn brand(id: &'static str, label: &'static str, words: &'static [&'static str]) -> Brand {
    Brand {
        id,
        label,
        words,
        setup: None,
    }
}

pub(crate) static BRANDS: &[Brand] = &[
    Brand {
        id: "reolink",
        label: "Reolink",
        words: &["reolink"],
        setup: Some(SetupKind::Reolink),
    },
    Brand {
        id: "ezviz",
        label: "EZVIZ",
        words: &["ezviz"],
        setup: Some(SetupKind::Ezviz),
    },
    brand("annke", "Annke", &["annke"]),
    brand(
        "hikvision",
        "Hikvision",
        &["hikvision", "app-webs", "dnvrs-webs", "dvrdvs"],
    ),
    brand("amcrest", "Amcrest", &["amcrest"]),
    brand("lorex", "Lorex", &["lorex"]),
    brand("imou", "Imou", &["imou"]),
    brand("dahua", "Dahua", &["dahua"]),
    brand("uniview", "Uniview", &["uniview"]),
    brand("axis", "Axis", &["axis"]),
    brand(
        "hanwha",
        "Hanwha Vision",
        &["hanwha", "wisenet", "samsung techwin"],
    ),
    brand("foscam", "Foscam", &["foscam"]),
    brand("bosch", "Bosch", &["bosch"]),
    brand("vivotek", "Vivotek", &["vivotek"]),
    brand("tplink_vigi", "TP-Link VIGI", &["vigi"]),
    brand("kasa", "TP-Link Kasa", &["kasa"]),
    brand("tapo", "TP-Link Tapo", &["tapo", "tp-link", "tplink"]),
    brand("xmeye", "XMeye", &["xmeye", "xiongmai"]),
    brand("ubiquiti", "Ubiquiti UniFi", &["ubiquiti", "unifi", "ubnt"]),
    brand("eufy", "Eufy", &["eufy"]),
    brand("aqara", "Aqara", &["aqara"]),
    brand("wyze", "Wyze", &["wyze"]),
    brand("xiaomi", "Xiaomi", &["xiaomi", "mijia"]),
    brand("tuya", "Tuya", &["tuya", "smart life"]),
];

pub(crate) fn by_id(id: &str) -> Option<&'static Brand> {
    BRANDS.iter().find(|b| b.id == id)
}

/// The brand `text` (a manufacturer, model, `Server` header…) names.
pub(crate) fn identify(text: &str) -> Option<&'static Brand> {
    let lowered = text.to_ascii_lowercase();
    // EZVIZ models are named CS-…, also in SADP replies.
    if lowered.trim_start().starts_with("cs-") {
        return by_id("ezviz");
    }
    BRANDS
        .iter()
        .find(|b| b.words.iter().any(|word| lowered.contains(word)))
}

/// Where the short look at a camera's other ports goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbePorts {
    pub http: u16,
    pub https: u16,
    /// EZVIZ's (and Hikvision's) command port.
    pub ezviz: u16,
    /// Tapo's ONVIF port.
    pub tapo_onvif: u16,
}

impl ProbePorts {
    pub(crate) const REAL: ProbePorts = ProbePorts {
        http: 80,
        https: 443,
        ezviz: 8000,
        tapo_onvif: 2020,
    };
}

/// What the look at the other ports found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Evidence {
    pub http_open: bool,
    pub https_open: bool,
    pub ezviz_open: bool,
    pub tapo_open: bool,
    /// A Reolink JSON API answered (without a password).
    pub reolink_api: bool,
    /// The web server's `Server` header.
    pub http_server: Option<String>,
}

/// A maker identified, and how sure that is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    pub brand: &'static Brand,
    /// The camera named itself, or its API answered; else only its ports
    /// look like it.
    pub confirmed: bool,
    /// How it was identified, in plain words.
    pub how: String,
}

/// What a check already knows, besides the look at the ports.
#[derive(Debug, Clone, Default)]
pub(crate) struct Known<'a> {
    /// ONVIF manufacturer, SADP model, RTSP `Server` header, or the
    /// operator's choice.
    pub names: Vec<&'a str>,
    pub rtsp_open: bool,
    pub onvif_answered: bool,
}

/// The maker, from what the camera said and what its ports show.
pub(crate) fn fingerprint(known: &Known<'_>, evidence: &Evidence) -> Option<Fingerprint> {
    if evidence.reolink_api {
        return by_id("reolink").map(|brand| Fingerprint {
            brand,
            confirmed: true,
            how: "its Reolink web API answered".into(),
        });
    }
    if let Some(brand) = known.names.iter().find_map(|name| identify(name)) {
        return Some(Fingerprint {
            brand,
            confirmed: true,
            how: "the camera names it".into(),
        });
    }
    if let Some(brand) = evidence.http_server.as_deref().and_then(identify) {
        return Some(Fingerprint {
            brand,
            confirmed: true,
            how: "its web server names it".into(),
        });
    }
    if evidence.ezviz_open && !known.rtsp_open && !known.onvif_answered && !evidence.http_open {
        return by_id("ezviz").map(|brand| Fingerprint {
            brand,
            confirmed: false,
            how: "port 8000 answers, with no RTSP, ONVIF or web page (as on EZVIZ cameras)".into(),
        });
    }
    if evidence.tapo_open {
        return by_id("tapo").map(|brand| Fingerprint {
            brand,
            confirmed: false,
            how: "ONVIF port 2020 is open (as on TP-Link Tapo cameras)".into(),
        });
    }
    None
}

/// Is `port` open (a TCP connection within `limit`)?
async fn open(ip: Ipv4Addr, port: u16, limit: Duration) -> bool {
    matches!(
        tokio::time::timeout(
            limit,
            tokio::net::TcpStream::connect(SocketAddr::from((ip, port)))
        )
        .await,
        Ok(Ok(_))
    )
}

/// The `Server` header of the camera's web page (no credentials, no
/// redirects followed, nothing kept but that header, bounded).
async fn http_server(ip: Ipv4Addr, port: u16, limits: Limits) -> Option<String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(limits.connect)
        .timeout(limits.reply)
        .build()
        .ok()?;
    let url = if port == 80 {
        format!("http://{ip}/")
    } else {
        format!("http://{ip}:{port}/")
    };
    let response = client.get(url).send().await.ok()?;
    let server = response.headers().get(reqwest::header::SERVER)?;
    let text: String = server
        .to_str()
        .ok()?
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    (!text.trim().is_empty()).then_some(text)
}

/// The short look at a camera's other ports. Returns what was found before
/// `cancel` or the time limits.
pub(crate) async fn probe(
    ip: Ipv4Addr,
    ports: ProbePorts,
    limits: Limits,
    cancel: &CancellationToken,
) -> Evidence {
    let look = async {
        let connect = limits.connect;
        let (http_open, https_open, ezviz_open, tapo_open) = tokio::join!(
            open(ip, ports.http, connect),
            open(ip, ports.https, connect),
            open(ip, ports.ezviz, connect),
            open(ip, ports.tapo_onvif, connect),
        );
        let mut evidence = Evidence {
            http_open,
            https_open,
            ezviz_open,
            tapo_open,
            ..Evidence::default()
        };
        if http_open || https_open {
            let api_ports = reolink::Ports {
                http: ports.http,
                https: ports.https,
            };
            // No password is sent: only the API's "please sign in" answer.
            let (api, server) = tokio::join!(
                reolink::Reolink::connect(ip, api_ports, true, limits),
                async {
                    if http_open {
                        http_server(ip, ports.http, limits).await
                    } else {
                        None
                    }
                }
            );
            evidence.reolink_api = api.is_ok();
            evidence.http_server = server;
        }
        evidence
    };
    let whole = limits.connect + limits.reply + limits.reply;
    tokio::select! {
        () = cancel.cancelled() => Evidence::default(),
        found = tokio::time::timeout(whole, look) => found.unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makers_are_named_by_their_words_product_lines_first() {
        let id = |text: &str| identify(text).map(|b| b.id);
        assert_eq!(id("HIKVISION"), Some("hikvision"));
        assert_eq!(id("App-webs/"), Some("hikvision"));
        assert_eq!(id("EZVIZ"), Some("ezviz"));
        assert_eq!(id("CS-C6N-A0-1C2WFR"), Some("ezviz"));
        assert_eq!(id("Amcrest"), Some("amcrest"));
        assert_eq!(id("Dahua Rtsp Server/3.0"), Some("dahua"));
        assert_eq!(id("TP-LINK VIGI C340"), Some("tplink_vigi"));
        assert_eq!(id("tp-link"), Some("tapo"));
        assert_eq!(id("Kasa KC110"), Some("kasa"));
        assert_eq!(id("Reolink"), Some("reolink"));
        assert_eq!(id("GStreamer RTSP server"), None);
        assert_eq!(id(""), None);
        // Ids are unique and only Reolink and EZVIZ can be set up.
        let ids: std::collections::HashSet<&str> = BRANDS.iter().map(|b| b.id).collect();
        assert_eq!(ids.len(), BRANDS.len());
        let settable: Vec<&str> = BRANDS
            .iter()
            .filter(|b| b.setup.is_some())
            .map(|b| b.id)
            .collect();
        assert_eq!(settable, ["reolink", "ezviz"]);
        assert_eq!(SetupKind::from_id(" EZVIZ "), Some(SetupKind::Ezviz));
        assert_eq!(SetupKind::from_id("hikvision"), None);
    }

    #[test]
    fn the_fingerprint_prefers_what_the_camera_says_and_marks_port_guesses() {
        let reolink = Evidence {
            https_open: true,
            reolink_api: true,
            ..Evidence::default()
        };
        let found = fingerprint(&Known::default(), &reolink).expect("reolink");
        assert_eq!((found.brand.id, found.confirmed), ("reolink", true));

        let ezviz_ports = Evidence {
            ezviz_open: true,
            ..Evidence::default()
        };
        let found = fingerprint(&Known::default(), &ezviz_ports).expect("ezviz");
        assert_eq!((found.brand.id, found.confirmed), ("ezviz", false));
        // A camera that names itself Hikvision is not guessed to be EZVIZ.
        let named = Known {
            names: vec!["HIKVISION"],
            ..Known::default()
        };
        let found = fingerprint(&named, &ezviz_ports).expect("hikvision");
        assert_eq!((found.brand.id, found.confirmed), ("hikvision", true));
        // Port 8000 with a web page or RTSP is not an EZVIZ guess.
        let with_web = Evidence {
            http_open: true,
            ..ezviz_ports.clone()
        };
        assert_eq!(fingerprint(&Known::default(), &with_web), None);
        let with_rtsp = Known {
            rtsp_open: true,
            ..Known::default()
        };
        assert_eq!(fingerprint(&with_rtsp, &ezviz_ports), None);
        let server = Evidence {
            http_open: true,
            http_server: Some("Hikvision-Webs".into()),
            ..Evidence::default()
        };
        assert_eq!(
            fingerprint(&Known::default(), &server).map(|f| f.brand.id),
            Some("hikvision")
        );
        let tapo = Evidence {
            tapo_open: true,
            ..Evidence::default()
        };
        assert_eq!(
            fingerprint(&Known::default(), &tapo).map(|f| (f.brand.id, f.confirmed)),
            Some(("tapo", false))
        );
        assert_eq!(fingerprint(&Known::default(), &Evidence::default()), None);
    }

    #[tokio::test]
    async fn the_probe_of_closed_ports_finds_nothing_and_stops_when_cancelled() {
        let closed = crate::discovery::detect::tests::closed_port();
        let ports = ProbePorts {
            http: closed,
            https: closed,
            ezviz: closed,
            tapo_onvif: closed,
        };
        let limits = Limits {
            connect: Duration::from_millis(200),
            reply: Duration::from_millis(200),
        };
        let cancel = CancellationToken::new();
        let found = probe(Ipv4Addr::LOCALHOST, ports, limits, &cancel).await;
        assert_eq!(found, Evidence::default());
        cancel.cancel();
        let started = std::time::Instant::now();
        let found = probe(Ipv4Addr::LOCALHOST, ports, limits, &cancel).await;
        assert_eq!(found, Evidence::default());
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
