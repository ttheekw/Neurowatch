//! The whole search → credentials → streams → camera flow against fake
//! devices on loopback: ONVIF (UDP WS-Discovery + HTTP SOAP with digest
//! auth), Hikvision SADP responders and RTSP servers. Loopback addresses
//! other than 127.0.0.1 (127.0.0.2, …) stand in for further devices.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct FakeDevice {
    pub(super) udp_port: u16,
    pub(super) http_port: u16,
    /// SOAP requests that carried the password (a WS-Security header), and
    /// those of them the device refused.
    pub(super) signed: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) refused: Arc<std::sync::atomic::AtomicUsize>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for FakeDevice {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(&text[start..end])
}

/// Does the request carry a valid digest for admin/secret?
fn authorized(request: &str) -> bool {
    let Some(user) = between(request, "<Username>", "</Username>") else {
        return false;
    };
    let password = between(request, "#PasswordDigest\">", "</Password>").unwrap_or_default();
    let nonce = between(request, "#Base64Binary\">", "</Nonce>").unwrap_or_default();
    let created = between(request, "<wsu:Created>", "</wsu:Created>").unwrap_or_default();
    let nonce = STANDARD.decode(nonce).unwrap_or_default();
    user == "admin" && password == onvif::password_digest(&nonce, created, "secret")
}

fn soap(body: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>{body}</s:Body></s:Envelope>"#
    )
}

fn answer(request: &str, http_port: u16, requires_auth: bool) -> (u16, String) {
    if request.contains("GetSystemDateAndTime") {
        return (200, soap("<GetSystemDateAndTimeResponse><UTCDateTime><Time><Hour>1</Hour><Minute>2</Minute><Second>3</Second></Time><Date><Year>2026</Year><Month>10</Month><Day>2</Day></Date></UTCDateTime></GetSystemDateAndTimeResponse>"));
    }
    if requires_auth && !authorized(request) {
        return (400, soap("<s:Fault><s:Code><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode></s:Code></s:Fault>"));
    }
    if request.contains("GetDeviceInformation") {
        return (200, soap("<GetDeviceInformationResponse><Manufacturer>HIKVISION</Manufacturer><Model>DS-2CD2143G2-I</Model><FirmwareVersion>V5.7</FirmwareVersion></GetDeviceInformationResponse>"));
    }
    if request.contains("GetCapabilities") {
        return (200, soap(&format!("<GetCapabilitiesResponse><Capabilities><Media><XAddr>http://192.0.2.99:{http_port}/onvif/media</XAddr></Media></Capabilities></GetCapabilitiesResponse>")));
    }
    if request.contains("GetProfiles") {
        return (
            200,
            soap(concat!(
                "<GetProfilesResponse>",
                r#"<Profiles token="Profile_101"><Name>mainStream</Name><VideoEncoderConfiguration><Encoding>H264</Encoding><Resolution><Width>2560</Width><Height>1440</Height></Resolution></VideoEncoderConfiguration></Profiles>"#,
                r#"<Profiles token="Profile_102"><Name>subStream</Name><VideoEncoderConfiguration><Encoding>H264</Encoding><Resolution><Width>640</Width><Height>360</Height></Resolution></VideoEncoderConfiguration></Profiles>"#,
                "</GetProfilesResponse>"
            )),
        );
    }
    if request.contains("GetStreamUri") {
        let channel = if request.contains("Profile_102") {
            "102"
        } else {
            "101"
        };
        return (200, soap(&format!("<GetStreamUriResponse><MediaUri><Uri>rtsp://192.0.2.99:554/Streaming/Channels/{channel}</Uri></MediaUri></GetStreamUriResponse>")));
    }
    (500, soap("<s:Fault/>"))
}

async fn fake_device(requires_auth: bool) -> FakeDevice {
    fake_device_at(requires_auth, "127.0.0.1", 0).await
}

/// A fake ONVIF device answering WS-Discovery on `ip:udp_port` (0: any port).
pub(super) async fn fake_device_at(requires_auth: bool, ip: &str, udp_port: u16) -> FakeDevice {
    let udp = tokio::net::UdpSocket::bind((ip, udp_port))
        .await
        .expect("udp");
    let http = tokio::net::TcpListener::bind((ip, 0)).await.expect("tcp");
    let udp_port = udp.local_addr().expect("addr").port();
    let http_port = http.local_addr().expect("addr").port();
    let probe_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        while let Ok((len, from)) = udp.recv_from(&mut buf).await {
            let request = String::from_utf8_lossy(&buf[..len]).into_owned();
            let Some(id) = between(&request, "<w:MessageID>uuid:", "</w:MessageID>") else {
                continue;
            };
            let reply = format!(
                concat!(
                    r#"<?xml version="1.0"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery">"#,
                    "<e:Header><a:RelatesTo>uuid:{id}</a:RelatesTo></e:Header><e:Body><d:ProbeMatches><d:ProbeMatch>",
                    "<a:EndpointReference><a:Address>urn:uuid:fake-camera</a:Address></a:EndpointReference>",
                    "<d:Types>dn:NetworkVideoTransmitter</d:Types>",
                    "<d:Scopes>onvif://www.onvif.org/name/Front%20Gate onvif://www.onvif.org/hardware/DS-2CD2143G2-I</d:Scopes>",
                    "<d:XAddrs>http://192.0.2.99:{port}/onvif/device_service</d:XAddrs>",
                    "</d:ProbeMatch></d:ProbeMatches></e:Body></e:Envelope>"
                ),
                id = id,
                port = http_port
            );
            let _ = udp.send_to(reply.as_bytes(), from).await;
        }
    });
    let signed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (signed_count, refused_count) = (Arc::clone(&signed), Arc::clone(&refused));
    let http_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = http.accept().await {
            let (signed, refused) = (Arc::clone(&signed_count), Arc::clone(&refused_count));
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let length = text[..head_end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if request.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&request);
                if text.contains("<Username>") {
                    signed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if requires_auth && !authorized(&text) {
                        refused.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let (status, body) = answer(&text, http_port, requires_auth);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    FakeDevice {
        udp_port,
        http_port,
        signed,
        refused,
        tasks: vec![probe_task, http_task],
    }
}

pub(super) async fn finished(
    service: &DiscoveryService,
    scan_id: &str,
    cameras: &[CameraConfig],
) -> ScanResults {
    for _ in 0..200 {
        let results = service.results(scan_id, cameras).expect("results");
        if results.status != ScanStatus::Running {
            return results;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("search did not finish");
}

pub(super) fn creds(password: &str) -> Option<Credentials> {
    Some(Credentials {
        username: "admin".into(),
        password: password.into(),
        allow_password_text: false,
    })
}

#[tokio::test]
async fn a_search_finds_the_camera_then_its_streams_with_its_own_password() {
    let device = fake_device(true).await;
    let service = DiscoveryService::for_test(device.udp_port);
    let started = service
        .start(Scope::Cidr("127.0.0.1/32".into()), false)
        .expect("started");
    assert_eq!(started.scope, "127.0.0.1");
    assert_eq!(started.total, 1);
    // One search at a time.
    assert!(service
        .start(Scope::Cidr("127.0.0.1/32".into()), false)
        .is_err());

    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.status, ScanStatus::Complete);
    assert_eq!(results.candidates.len(), 1, "{results:?}");
    let candidate = &results.candidates[0];
    assert_eq!(candidate.address, "127.0.0.1");
    assert_eq!(candidate.state, CandidateState::CredentialsNeeded);
    assert_eq!(candidate.name.as_deref(), Some("Front Gate"));
    assert_eq!(candidate.model.as_deref(), Some("DS-2CD2143G2-I"));

    let wrong = service
        .profiles(&candidate.candidate_id, creds("guess"), false, &[])
        .await;
    assert_eq!(
        wrong.unwrap_err().0,
        "The camera refused that username and password."
    );

    let (shown, streams, main, sub) = service
        .profiles(&candidate.candidate_id, creds("secret"), false, &[])
        .await
        .expect("streams");
    assert_eq!(shown.manufacturer.as_deref(), Some("HIKVISION"));
    assert_eq!(streams.len(), 2);
    assert!(
        streams.iter().all(|s| s.url.is_none()),
        "no URLs unless asked"
    );
    assert_eq!(
        (streams[0].width, streams[0].height),
        (Some(2560), Some(1440))
    );
    assert_eq!((main.as_deref(), sub.as_deref()), (Some("s1"), Some("s2")));

    let camera = service
        .build_camera(&candidate.candidate_id, "s1", Some("s2"), None)
        .expect("camera");
    // Advertised 192.0.2.99 is replaced by the address that answered.
    assert_eq!(camera.url, "rtsp://127.0.0.1:554/Streaming/Channels/101");
    assert_eq!(
        camera.sub_url.as_deref(),
        Some("rtsp://127.0.0.1:554/Streaming/Channels/102")
    );
    assert_eq!(camera.name, "Front Gate");
    assert_eq!(camera.username.as_deref(), Some("admin"));
    assert_eq!(
        camera.password_b64.as_deref(),
        Some(STANDARD.encode("secret").as_str())
    );
    assert_eq!(camera.streams.len(), 2);
    assert_eq!(
        camera.discovery,
        Some(DiscoveryIdentity {
            endpoint_reference: "urn:uuid:fake-camera".into(),
            source: Some("Profile_101".into())
        })
    );
    // Where it answered ONVIF, for its events and PTZ later.
    assert!(camera
        .onvif
        .as_ref()
        .is_some_and(|onvif| onvif.device_url.starts_with("http://127.0.0.1")));

    // Once added, the next look at the same search says so.
    let cameras = vec![camera];
    let again = service
        .results(&started.scan_id, &cameras)
        .expect("results");
    assert_eq!(again.candidates[0].state, CandidateState::AlreadyAdded);
    assert_eq!(
        again.candidates[0]
            .matched_camera
            .as_ref()
            .map(|c| c.name.as_str()),
        Some("Front Gate")
    );

    service.forget_credentials(&candidate.candidate_id);
    let after = service
        .build_camera(&candidate.candidate_id, "s1", None, Some("Gate"))
        .expect("camera");
    assert_eq!(after.username, None);
}

#[tokio::test]
async fn an_open_camera_is_ready_and_recognised_from_its_streams() {
    let device = fake_device(false).await;
    let service = DiscoveryService::for_test(device.udp_port);
    let mut existing = CameraConfig::new(
        "Old entry",
        "rtsp://user:pw@127.0.0.1/Streaming/Channels/101",
    );
    existing.id = "old".into();
    let started = service
        .start(Scope::Cidr("127.0.0.1/32".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.candidates[0].state, CandidateState::Ready);
    let matched = service
        .results(&started.scan_id, &[existing])
        .expect("results");
    assert_eq!(matched.candidates[0].state, CandidateState::AlreadyAdded);
}

#[tokio::test]
async fn a_typed_address_is_looked_up_and_a_shared_address_is_only_a_possible_match() {
    let device = fake_device(true).await;
    let service = DiscoveryService::for_test(device.udp_port);
    let mut manual = CameraConfig::new("Hand entered", "rtsp://127.0.0.1:8554/other");
    manual.id = "m".into();
    let candidate = service
        .lookup("127.0.0.1", Some(device.http_port), false, &[manual])
        .await
        .expect("candidate");
    assert_eq!(candidate.state, CandidateState::PossibleMatch);
    assert_eq!(candidate.matched_camera.map(|c| c.id), Some("m".into()));
    assert!(service.lookup("rtsp://x", None, false, &[]).await.is_err());
    assert!(
        service.lookup("8.8.8.8", None, true, &[]).await.is_err(),
        "portal stays private"
    );
}

#[tokio::test]
async fn a_search_can_be_cancelled_and_expired_ids_are_refused() {
    let device = fake_device(true).await;
    let service = DiscoveryService::for_test(device.udp_port);
    let started = service
        .start(Scope::Cidr("127.0.0.0/24".into()), false)
        .expect("started");
    service.cancel(&started.scan_id).expect("cancel");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.status, ScanStatus::Cancelled);
    assert!(service.results("nope", &[]).is_err());
    assert!(service.build_camera("nope", "s1", None, None).is_err());
    assert!(
        service
            .start(Scope::Cidr("10.0.0.0/16".into()), false)
            .is_err(),
        "bounded"
    );
}

#[tokio::test]
async fn a_refusal_with_the_right_password_is_not_reported_as_a_wrong_password() {
    let device = fake_device(true).await;
    let url = format!("http://127.0.0.1:{}/onvif/device_service", device.http_port);
    let client = SoapClient::new().expect("client");
    // The bare attempt is "not authorized"; the signed one reaches the
    // service, which does not know the action: that is the answer.
    let unknown = client
        .call(&url, "<tds:SomethingUnknown/>", creds("secret").as_ref())
        .await;
    assert!(
        matches!(unknown, Err(OnvifError::Invalid(_))),
        "{unknown:?}"
    );
    let wrong = client
        .call(&url, "<tds:SomethingUnknown/>", creds("nope").as_ref())
        .await;
    assert_eq!(wrong, Err(OnvifError::Unauthorized));
}

/// A port nothing listens on (TCP and UDP alike, as far as tests go).
pub(super) fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

/// A MAC address of its own for each device address: `bc:ba:` and the
/// address's four bytes.
pub(super) fn mac_of(address: &str) -> String {
    let octets = address.parse::<Ipv4Addr>().expect("address").octets();
    format!(
        "bc-ba-{:02x}-{:02x}-{:02x}-{:02x}",
        octets[0], octets[1], octets[2], octets[3]
    )
}

pub(super) fn sadp_reply(address: &str, serial: &str, http_port: u16, activated: bool) -> String {
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?><ProbeMatch><Uuid>X</Uuid><Types>inquiry</Types>"#,
            "<DeviceType>139913</DeviceType><DeviceDescription>DS-2CD2143G2-I</DeviceDescription>",
            "<DeviceSN>{serial}</DeviceSN><CommandPort>8000</CommandPort><HttpPort>{http_port}</HttpPort>",
            "<MAC>{mac}</MAC><IPv4Address>{address}</IPv4Address>",
            "<IPv4SubnetMask>255.255.255.0</IPv4SubnetMask><IPv4Gateway>0.0.0.0</IPv4Gateway><DHCP>false</DHCP>",
            "<SoftwareVersion>V5.7.3build 220112</SoftwareVersion><Activated>{activated}</Activated></ProbeMatch>"
        ),
        serial = serial,
        http_port = http_port,
        mac = mac_of(address),
        address = address,
        activated = activated
    )
}

/// A loopback stand-in for the cameras on a link answering one maker's
/// discovery protocol: `answer` gives the replies to each datagram (none for
/// most), sent back to the sender, and every datagram is kept.
pub(super) struct FakeLink {
    pub(super) address: SocketAddr,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeLink {
    /// Datagrams received that `which` picks.
    pub(super) fn count(&self, which: impl Fn(&[u8]) -> bool) -> usize {
        lock_received(&self.received)
            .iter()
            .filter(|d| which(d))
            .count()
    }

    /// The datagrams received that `which` picks.
    pub(super) fn received(&self, which: impl Fn(&[u8]) -> bool) -> Vec<Vec<u8>> {
        lock_received(&self.received)
            .iter()
            .filter(|d| which(d))
            .cloned()
            .collect()
    }
}

fn lock_received(received: &Mutex<Vec<Vec<u8>>>) -> MutexGuard<'_, Vec<Vec<u8>>> {
    received
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) async fn fake_link(answer: impl Fn(&[u8]) -> Vec<Vec<u8>> + Send + 'static) -> FakeLink {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("udp");
    let address = socket.local_addr().expect("addr");
    let received = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&received);
    let task = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok((len, from)) = socket.recv_from(&mut buf).await {
            let datagram = buf[..len].to_vec();
            lock_received(&kept).push(datagram.clone());
            for reply in answer(&datagram) {
                let _ = socket.send_to(&reply, from).await;
            }
        }
    });
    FakeLink {
        address,
        received,
        task,
    }
}

pub(super) fn is_sadp_inquiry(datagram: &[u8]) -> bool {
    let text = String::from_utf8_lossy(datagram);
    text.contains("<Probe>") && text.contains("<Types>inquiry</Types>")
}

/// A SADP responder: every inquiry gets one reply per device, as a real
/// network of Hikvision devices answers.
pub(super) async fn fake_sadp(replies: Vec<String>) -> FakeLink {
    fake_link(move |datagram| {
        if is_sadp_inquiry(datagram) {
            replies.iter().map(|r| r.clone().into_bytes()).collect()
        } else {
            Vec::new()
        }
    })
    .await
}

/// An RTSP server on `ip:port` answering OPTIONS with `server` (if any).
async fn fake_rtsp(
    ip: &str,
    port: u16,
    server: Option<&'static str>,
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind((ip, port))
        .await
        .expect("rtsp listen");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let server = server
                .map(|s| format!("Server: {s}\r\n"))
                .unwrap_or_default();
            let reply =
                format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\n{server}Public: OPTIONS, DESCRIBE\r\n\r\n");
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    })
}

pub(super) fn ports(ws_discovery: u16) -> Ports {
    Ports {
        ws_discovery,
        onvif_http: closed_port(),
        ..Ports::NONE
    }
}

pub(super) fn by_address<'a>(results: &'a ScanResults, address: &str) -> &'a DiscoveryCandidate {
    results
        .candidates
        .iter()
        .find(|c| c.address == address)
        .unwrap_or_else(|| panic!("{address} not found in {results:?}"))
}

#[tokio::test]
async fn sadp_finds_hikvision_cameras_with_onvif_off_and_flags_unactivated_ones() {
    let http = closed_port();
    let sadp = fake_sadp(vec![
        sadp_reply(
            "127.0.0.1",
            "DS-2CD2143G2-I20220101AAWRJ00000001",
            http,
            true,
        ),
        sadp_reply(
            "127.0.0.2",
            "DS-2CD2143G2-I20220101AAWRJ00000002",
            http,
            false,
        ),
        // Outside the range typed: a loopback address is no device's; the
        // other is on another network.
        sadp_reply(
            "127.0.0.9",
            "DS-2CD2143G2-I20220101AAWRJ00000009",
            http,
            true,
        ),
        sadp_reply(
            "10.99.0.5",
            "DS-2CD2143G2-I20220101AAWRJ00000005",
            http,
            true,
        ),
    ])
    .await;
    let service = DiscoveryService::with_ports(Ports {
        sadp: Some(sadp.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1-2".into()), false)
        .expect("started");
    assert_eq!((started.scope.as_str(), started.total), ("127.0.0.1-2", 2));
    let results = finished(&service, &started.scan_id, &[]).await;
    assert!(sadp.count(is_sadp_inquiry) >= 1);
    // The device outside the range typed, on none of this computer's
    // networks, is listed as on the wrong subnet; the loopback address
    // outside the range is no device's.
    assert_eq!(results.candidates.len(), 3, "{results:?}");
    let elsewhere = by_address(&results, "10.99.0.5");
    assert!(elsewhere.wrong_subnet);
    assert_eq!(elsewhere.state, CandidateState::Unavailable);
    assert!(
        elsewhere.note.as_deref().is_some_and(|n| n
            .starts_with("Wrong subnet: camera is on 10.99.0.5, outside the network searched.")),
        "{elsewhere:?}"
    );

    let camera = by_address(&results, "127.0.0.1");
    assert_eq!(camera.state, CandidateState::CredentialsNeeded);
    assert_eq!(camera.manufacturer.as_deref(), Some("Hikvision"));
    assert_eq!(camera.model.as_deref(), Some("DS-2CD2143G2-I"));
    assert_eq!(
        camera.serial.as_deref(),
        Some("DS-2CD2143G2-I20220101AAWRJ00000001")
    );
    assert!(camera.mac.is_some());
    assert_eq!(camera.found_by, ["sadp"]);
    assert_eq!(camera.activated, Some(true));
    assert!(!camera.stream_url_needed);
    assert!(
        camera
            .note
            .as_deref()
            .is_some_and(|n| n.contains("Hikvision stream addresses")),
        "{camera:?}"
    );

    let inactive = by_address(&results, "127.0.0.2");
    assert_eq!(inactive.state, CandidateState::Unavailable);
    assert_eq!(inactive.activated, Some(false));
    assert!(inactive
        .note
        .as_deref()
        .is_some_and(|n| n.starts_with("Not activated")));
    let refused = service
        .profiles(&inactive.candidate_id, creds("secret"), true, &[])
        .await
        .unwrap_err();
    assert!(refused.0.starts_with("Not activated"), "{refused}");

    // ONVIF off: Hikvision's stream paths, and the camera is added with them.
    let (_, streams, main, sub) = service
        .profiles(&camera.candidate_id, creds("secret"), true, &[])
        .await
        .expect("streams");
    assert_eq!(
        streams.iter().map(|s| s.url.as_deref()).collect::<Vec<_>>(),
        [
            Some("rtsp://127.0.0.1:554/Streaming/Channels/101"),
            Some("rtsp://127.0.0.1:554/Streaming/Channels/102")
        ]
    );
    let added = service
        .build_camera(
            &camera.candidate_id,
            main.as_deref().expect("main"),
            sub.as_deref(),
            None,
        )
        .expect("camera");
    assert_eq!(added.url, "rtsp://127.0.0.1:554/Streaming/Channels/101");
    assert_eq!(added.name, "Hikvision DS-2CD2143G2-I");
    assert_eq!(added.username.as_deref(), Some("admin"));
    assert_eq!(added.discovery, None);
}

#[tokio::test]
async fn a_camera_found_by_onvif_and_sadp_is_one_result_with_both_details() {
    let device = fake_device(false).await;
    let sadp = fake_sadp(vec![sadp_reply(
        "127.0.0.1",
        "DS-2CD2143G2-I20220101AAWRJ00000001",
        device.http_port,
        true,
    )])
    .await;
    let service = DiscoveryService::with_ports(Ports {
        sadp: Some(sadp.address),
        ..ports(device.udp_port)
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.candidates.len(), 1, "{results:?}");
    let camera = &results.candidates[0];
    // ONVIF's answer wins; SADP adds what only it knows.
    assert_eq!(camera.name.as_deref(), Some("Front Gate"));
    assert_eq!(camera.manufacturer.as_deref(), Some("HIKVISION"));
    assert_eq!(camera.state, CandidateState::Ready);
    assert_eq!(
        camera.serial.as_deref(),
        Some("DS-2CD2143G2-I20220101AAWRJ00000001")
    );
    assert_eq!(camera.found_by, ["onvif", "sadp"]);
    assert_eq!(
        camera.endpoint_reference.as_deref(),
        Some("urn:uuid:fake-camera")
    );
    assert_eq!(camera.note, None);
}

#[tokio::test]
async fn the_rtsp_port_check_finds_devices_that_answer_nothing_else() {
    let rtsp_port = closed_port();
    let _dahua = fake_rtsp("127.0.0.1", rtsp_port, Some("Dahua Rtsp Server/3.0")).await;
    let _unknown = fake_rtsp("127.0.0.3", rtsp_port, None).await;
    // An ONVIF camera that also serves RTSP is listed once, as ONVIF.
    let onvif = fake_device_at(false, "127.0.0.4", 0).await;
    let _onvif_rtsp = fake_rtsp("127.0.0.4", rtsp_port, Some("Hikvision")).await;
    let service = DiscoveryService::with_ports(Ports {
        rtsp: Some(rtsp_port),
        ..ports(onvif.udp_port)
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1-4".into()), false)
        .expect("started");
    assert_eq!(started.total, 4);
    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.status, ScanStatus::Complete);
    assert_eq!((results.probed, results.total), (4, 4));
    assert_eq!(results.candidates.len(), 3, "{results:?}");

    let dahua = by_address(&results, "127.0.0.1");
    assert_eq!(dahua.found_by, ["rtsp"]);
    assert_eq!(dahua.manufacturer.as_deref(), Some("Dahua"));
    assert_eq!(dahua.state, CandidateState::CredentialsNeeded);
    let (_, streams, _, _) = service
        .profiles(&dahua.candidate_id, creds("secret"), true, &[])
        .await
        .expect("streams");
    assert_eq!(
        streams[0].url.as_deref(),
        Some("rtsp://127.0.0.1:554/cam/realmonitor?channel=1&subtype=0")
    );

    let unknown = by_address(&results, "127.0.0.3");
    assert_eq!(unknown.found_by, ["rtsp"]);
    assert_eq!(unknown.manufacturer, None);
    assert_eq!(unknown.state, CandidateState::Unavailable);
    assert!(unknown.stream_url_needed);
    let refused = service
        .profiles(&unknown.candidate_id, creds("secret"), true, &[])
        .await
        .unwrap_err();
    assert!(refused.0.contains("stream URL"), "{refused}");

    let camera = by_address(&results, "127.0.0.4");
    assert_eq!(camera.found_by, ["onvif"]);
    assert_eq!(camera.name.as_deref(), Some("Front Gate"));
}

#[tokio::test]
async fn cameras_sharing_a_cloned_identity_are_listed_once_per_address() {
    let first = fake_device_at(false, "127.0.0.1", 0).await;
    let _second = fake_device_at(false, "127.0.0.2", first.udp_port).await;
    let service = DiscoveryService::for_test(first.udp_port);
    let started = service
        .start(Scope::Cidr("127.0.0.1-2".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    let mut addresses: Vec<_> = results
        .candidates
        .iter()
        .map(|c| c.address.as_str())
        .collect();
    addresses.sort_unstable();
    assert_eq!(addresses, ["127.0.0.1", "127.0.0.2"]);
    assert!(results
        .candidates
        .iter()
        .all(|c| c.endpoint_reference.as_deref() == Some("urn:uuid:fake-camera")));
}

#[test]
fn an_interface_search_probes_its_network_or_the_part_around_the_recorder() {
    let lan = interface_plan(Ipv4Addr::new(192, 168, 1, 20), 24);
    assert_eq!(lan.label, "192.168.1.0/24");
    assert_eq!(lan.unicast.count(), 254);
    assert_eq!(lan.multicast_from, Some(Ipv4Addr::new(192, 168, 1, 20)));

    let big = interface_plan(Ipv4Addr::new(10, 0, 5, 20), 16);
    assert_eq!(
        big.label,
        "10.0.5.0/24 (the part of 10.0.0.0/16 around this recorder)"
    );
    assert_eq!(big.unicast.count(), 254);
    assert!(big.unicast.contains(Ipv4Addr::new(10, 0, 5, 1)));
    // Answers from anywhere on the network are kept (multicast reaches it all).
    assert!(big.accept.contains(Ipv4Addr::new(10, 0, 200, 1)));

    let slash22 = interface_plan(Ipv4Addr::new(10, 0, 5, 20), 22);
    assert_eq!(slash22.unicast.count(), 1022);
}

#[test]
fn the_grid_stream_is_suggested_even_when_sizes_are_unknown() {
    let address = Ipv4Addr::new(192, 168, 1, 64);
    // Hikvision with ONVIF off: its 101/102 paths, sizes unknown.
    let (main, sub) = suggested_streams(&hikvision_streams(address));
    assert_eq!(main.as_deref(), Some("s1"));
    assert_eq!(sub.as_deref(), Some("s2"));
    let (main, sub) = suggested_streams(&numbered(onvif::dahua_profiles(address)));
    assert_eq!((main.as_deref(), sub.as_deref()), (Some("s1"), Some("s2")));

    // Known sizes still decide: the largest is main, the smallest the grid.
    let sized = |w: u32, h: u32| MediaProfile {
        token: format!("{w}x{h}"),
        name: String::new(),
        width: Some(w),
        height: Some(h),
        encoding: None,
        audio_codec: None,
        audio_sample_rate: None,
    };
    let streams = numbered(vec![
        (sized(640, 360), "rtsp://cam/sub".into()),
        (sized(2560, 1440), "rtsp://cam/main".into()),
        (sized(1280, 720), "rtsp://cam/third".into()),
    ]);
    let (main, sub) = suggested_streams(&streams);
    assert_eq!((main.as_deref(), sub.as_deref()), (Some("s2"), Some("s1")));

    // One stream: no separate grid stream.
    let (main, sub) = suggested_streams(&streams[1..2]);
    assert_eq!((main.as_deref(), sub), (Some("s2"), None));
}

#[test]
fn a_cached_candidate_never_shows_its_password_in_debug_output() {
    let mut candidate = new_candidate(
        "c1".into(),
        Ipv4Addr::new(10, 0, 0, 9),
        blank_probe(),
        Vec::new(),
    );
    candidate.credentials = creds("Hq4-candidate-pw-never-printed-8Ls");
    for text in [format!("{candidate:?}"), format!("{candidate:#?}")] {
        assert!(text.contains("Candidate"), "{text}");
        assert!(text.contains("Credentials"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        assert!(
            !text.contains("Hq4-candidate-pw-never-printed-8Ls"),
            "{text}"
        );
        assert!(!text.contains("never-printed"), "{text}");
    }
}

// ---------------------------------------------------------------------------
// Cross-subnet discovery: devices heard on the link with an address on
// another network (factory 192.0.0.64, link-local 169.254.x.x, another
// private network), by each maker's protocol, merged by MAC address.
// ---------------------------------------------------------------------------

/// The recorder's place in these tests: 192.168.50.10/24, gateway .1.
const RECORDER: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 10);

pub(super) fn is_dahua_search(datagram: &[u8]) -> bool {
    datagram.get(4..8) == Some(b"DHIP".as_slice())
        && String::from_utf8_lossy(datagram).contains("DHDiscover.search")
}

pub(super) fn is_xiongmai(datagram: &[u8], id: u16) -> bool {
    datagram.first() == Some(&0xFF) && datagram.get(14..16) == Some(id.to_le_bytes().as_slice())
}

pub(super) fn dahua_device(
    address: &str,
    mac: &str,
    init: u64,
    http_port: u16,
) -> serde_json::Value {
    serde_json::json!({
        "DeviceType": "IPC-HDW2431T-AS-S2",
        "SerialNo": format!("6J0{}", address.replace('.', "")),
        "Version": "2.800.0000000.25.R",
        "Vendor": "Amcrest",
        "HttpPort": http_port,
        "Init": init,
        "mac": mac,
        "IPv4Address": {
            "IPAddress": address,
            "SubnetMask": "255.255.255.0",
            "DefaultGateway": "192.168.1.1",
            "DhcpEnable": false
        }
    })
}

pub(super) async fn fake_dahua(devices: Vec<serde_json::Value>) -> FakeLink {
    fake_link(move |datagram| {
        if is_dahua_search(datagram) {
            devices.iter().map(dahua::reply_for_test).collect()
        } else {
            Vec::new()
        }
    })
    .await
}

pub(super) fn xiongmai_settings(address: Ipv4Addr, mac: &str) -> serde_json::Value {
    serde_json::json!({
        "HostIP": xiongmai::to_hex(address),
        "Submask": xiongmai::to_hex(Ipv4Addr::new(255, 255, 255, 0)),
        "GateWay": xiongmai::to_hex(Ipv4Addr::new(192, 168, 1, 1)),
        "MAC": mac,
        "SN": format!("sn{}", u32::from(address)),
        "HostName": "LocalHost",
        "TCPPort": 34567,
        "HttpPort": closed_port(),
        "Version": "V5.00.R02.000529B4.10010.040600.0020000",
    })
}

fn wrong_subnet_service(ports: Ports) -> DiscoveryService {
    DiscoveryService::with_ports(ports).with_recorder(RECORDER, 24)
}

#[tokio::test]
async fn sadp_lists_factory_and_link_local_devices_as_on_the_wrong_subnet() {
    let http = closed_port();
    let sadp = fake_sadp(vec![
        sadp_reply("127.0.0.1", "SN-INSIDE", http, true),
        // Hikvision's legacy factory address (not a private address).
        sadp_reply("192.0.0.64", "SN-FACTORY", http, true),
        // Link-local, never activated.
        sadp_reply("169.254.12.34", "SN-LINKLOCAL", http, false),
        // Another private network.
        sadp_reply("192.168.1.64", "SN-OTHER", http, true),
        // On the recorder's own network, but outside the range typed: it is
        // reachable, and not what was searched.
        sadp_reply("192.168.50.77", "SN-SAME-LAN", http, true),
        // No device has these addresses.
        sadp_reply("0.0.0.0", "SN-NONE", http, true),
        sadp_reply("255.255.255.255", "SN-BCAST", http, true),
        sadp_reply("224.0.0.1", "SN-MCAST", http, true),
    ])
    .await;
    let service = wrong_subnet_service(Ports {
        sadp: Some(sadp.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    let mut addresses: Vec<&str> = results
        .candidates
        .iter()
        .map(|c| c.address.as_str())
        .collect();
    addresses.sort_unstable();
    assert_eq!(
        addresses,
        ["127.0.0.1", "169.254.12.34", "192.0.0.64", "192.168.1.64"],
        "{results:?}"
    );

    let inside = by_address(&results, "127.0.0.1");
    assert!(!inside.wrong_subnet);
    assert_eq!(inside.recorder_network, None);
    assert_eq!(inside.ip_fix_support, None);

    let factory = by_address(&results, "192.0.0.64");
    assert!(factory.wrong_subnet);
    assert_eq!(factory.state, CandidateState::Unavailable);
    assert_eq!(factory.found_by, ["sadp"]);
    assert_eq!(factory.mac.as_deref(), Some("bc:ba:c0:00:00:40"));
    assert_eq!(factory.serial.as_deref(), Some("SN-FACTORY"));
    assert_eq!(factory.subnet_mask.as_deref(), Some("255.255.255.0"));
    assert_eq!(factory.gateway, None, "0.0.0.0 is no gateway");
    assert_eq!(factory.dhcp_enabled, Some(false));
    assert_eq!(factory.activated, Some(true));
    assert_eq!(
        factory.recorder_network.as_deref(),
        Some("192.168.50.10/24")
    );
    assert_eq!(factory.ip_fix_support, Some(IpFixSupport::Supported));
    let note = factory.note.as_deref().unwrap_or_default();
    assert!(
        note.starts_with(
            "Wrong subnet: camera is on 192.0.0.64, this recorder is on 192.168.50.10/24."
        ),
        "{note}"
    );
    assert!(note.contains("Fix IP"), "{note}");

    let link_local = by_address(&results, "169.254.12.34");
    assert!(link_local.wrong_subnet);
    assert_eq!(link_local.activated, Some(false));
    assert_eq!(
        link_local.ip_fix_support,
        Some(IpFixSupport::NeedsActivation)
    );
    assert!(
        link_local
            .note
            .as_deref()
            .is_some_and(|n| n.contains("Not activated yet: activate it first")),
        "{link_local:?}"
    );
    assert!(by_address(&results, "192.168.1.64").wrong_subnet);

    // Never contacted: no device service to ask, and nothing to add.
    for address in ["192.0.0.64", "169.254.12.34", "192.168.1.64"] {
        let shown = by_address(&results, address);
        let cached = service.candidate(&shown.candidate_id).expect("cached");
        assert!(cached.device_urls.is_empty(), "{address}");
        let refused = service
            .profiles(&shown.candidate_id, creds("secret"), true, &[])
            .await
            .unwrap_err();
        assert!(refused.0.starts_with("Wrong subnet"), "{refused}");
    }
}

#[tokio::test]
async fn dahua_dhdiscover_finds_devices_on_and_off_the_network() {
    let http = closed_port();
    let dahua = fake_dahua(vec![
        dahua_device("127.0.0.1", "3c-ef-8c-00-00-01", 2, http),
        // Dahua's factory address, on another network.
        dahua_device("192.168.1.108", "3c-ef-8c-00-00-02", 2, http),
        // Link-local and never initialised.
        dahua_device("169.254.1.108", "3c-ef-8c-00-00-03", 1, http),
    ])
    .await;
    let service = wrong_subnet_service(Ports {
        dahua: Some(dahua.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert!(dahua.count(is_dahua_search) >= 1);
    assert_eq!(results.candidates.len(), 3, "{results:?}");

    let inside = by_address(&results, "127.0.0.1");
    assert_eq!(inside.found_by, ["dahua"]);
    assert_eq!(inside.manufacturer.as_deref(), Some("Amcrest (Dahua)"));
    assert_eq!(inside.model.as_deref(), Some("IPC-HDW2431T-AS-S2"));
    assert_eq!(inside.mac.as_deref(), Some("3c:ef:8c:00:00:01"));
    assert_eq!(inside.initialized, Some(true));
    // ONVIF off: Dahua's stream paths.
    assert_eq!(inside.state, CandidateState::CredentialsNeeded);
    let (_, streams, _, _) = service
        .profiles(&inside.candidate_id, creds("secret"), true, &[])
        .await
        .expect("streams");
    assert_eq!(
        streams[0].url.as_deref(),
        Some("rtsp://127.0.0.1:554/cam/realmonitor?channel=1&subtype=0")
    );

    let factory = by_address(&results, "192.168.1.108");
    assert!(factory.wrong_subnet);
    assert_eq!(factory.found_by, ["dahua"]);
    assert_eq!(factory.subnet_mask.as_deref(), Some("255.255.255.0"));
    assert_eq!(factory.gateway.as_deref(), Some("192.168.1.1"));
    assert_eq!(factory.dhcp_enabled, Some(false));
    // Discovery only: honest about the address change.
    assert_eq!(factory.ip_fix_support, Some(IpFixSupport::DiscoveryOnly));
    assert!(
        factory
            .note
            .as_deref()
            .is_some_and(|n| n.contains("cannot change their address yet")),
        "{factory:?}"
    );

    let uninitialised = by_address(&results, "169.254.1.108");
    assert_eq!(uninitialised.initialized, Some(false));
    assert_eq!(
        uninitialised.ip_fix_support,
        Some(IpFixSupport::DiscoveryOnly)
    );
    assert!(
        uninitialised
            .note
            .as_deref()
            .is_some_and(|n| n.contains("Not initialised yet")),
        "{uninitialised:?}"
    );
}

#[tokio::test]
async fn an_uninitialised_dahua_device_on_the_network_cannot_be_added_yet() {
    let dahua = fake_dahua(vec![dahua_device(
        "127.0.0.1",
        "3c-ef-8c-00-00-04",
        1,
        closed_port(),
    )])
    .await;
    let service = wrong_subnet_service(Ports {
        dahua: Some(dahua.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    let device = by_address(&results, "127.0.0.1");
    assert_eq!(device.state, CandidateState::Unavailable);
    assert!(!device.wrong_subnet);
    let refused = service
        .profiles(&device.candidate_id, creds("secret"), true, &[])
        .await
        .unwrap_err();
    assert!(refused.0.starts_with("Not initialised yet"), "{refused}");
}

#[tokio::test]
async fn the_xiongmai_discovery_finds_devices_on_and_off_the_network() {
    let inside = xiongmai_settings(Ipv4Addr::LOCALHOST, "00:12:31:00:00:01");
    let outside = xiongmai_settings(Ipv4Addr::new(192, 168, 1, 10), "00:12:31:00:00:02");
    let devices = [inside, outside];
    let xm = fake_link(move |datagram| {
        if is_xiongmai(datagram, xiongmai::SEARCH) {
            devices.iter().map(xiongmai::reply_for_test).collect()
        } else {
            Vec::new()
        }
    })
    .await;
    let service = wrong_subnet_service(Ports {
        xiongmai: Some(xm.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert!(xm.count(|d| is_xiongmai(d, xiongmai::SEARCH)) >= 1);
    assert_eq!(results.candidates.len(), 2, "{results:?}");

    let on = by_address(&results, "127.0.0.1");
    assert_eq!(on.found_by, ["xiongmai"]);
    assert_eq!(on.manufacturer.as_deref(), Some("Xiongmai"));
    assert!(!on.wrong_subnet);

    let off = by_address(&results, "192.168.1.10");
    assert!(off.wrong_subnet);
    assert_eq!(off.found_by, ["xiongmai"]);
    assert_eq!(off.mac.as_deref(), Some("00:12:31:00:00:02"));
    assert_eq!(off.subnet_mask.as_deref(), Some("255.255.255.0"));
    assert_eq!(off.gateway.as_deref(), Some("192.168.1.1"));
    assert_eq!(off.ip_fix_support, Some(IpFixSupport::Supported));
    assert!(service
        .candidate(&off.candidate_id)
        .expect("cached")
        .device_urls
        .is_empty());
}

#[tokio::test]
async fn one_device_answering_several_makers_protocols_is_one_result_by_mac() {
    let mac = "bc-ba-c2-aa-bb-cc";
    // SADP hears it on this network; the Xiongmai discovery hears the same
    // MAC address at a factory address on another network.
    let sadp = fake_sadp(vec![
        sadp_reply("127.0.0.1", "SN-1", closed_port(), true).replace(&mac_of("127.0.0.1"), mac)
    ])
    .await;
    let xm_settings = [
        xiongmai_settings(Ipv4Addr::new(192, 168, 1, 10), "BC:BA:C2:AA:BB:CC"),
        // Two other devices, off the network, both answering two protocols.
        xiongmai_settings(Ipv4Addr::new(10, 1, 1, 5), "00:12:31:00:00:09"),
    ];
    let xm = fake_link(move |datagram| {
        if is_xiongmai(datagram, xiongmai::SEARCH) {
            xm_settings.iter().map(xiongmai::reply_for_test).collect()
        } else {
            Vec::new()
        }
    })
    .await;
    let dahua = fake_dahua(vec![dahua_device(
        "10.1.1.6",
        "00-12-31-00-00-09",
        2,
        closed_port(),
    )])
    .await;
    let service = wrong_subnet_service(Ports {
        sadp: Some(sadp.address),
        dahua: Some(dahua.address),
        xiongmai: Some(xm.address),
        ..ports(closed_port())
    });
    let started = service
        .start(Scope::Cidr("127.0.0.1".into()), false)
        .expect("started");
    let results = finished(&service, &started.scan_id, &[]).await;
    assert_eq!(results.candidates.len(), 2, "{results:?}");

    // The address this recorder can reach wins; it is not on the wrong subnet.
    let merged = by_address(&results, "127.0.0.1");
    assert_eq!(merged.found_by, ["sadp", "xiongmai"]);
    assert_eq!(merged.mac.as_deref(), Some("bc:ba:c2:aa:bb:cc"));
    assert!(!merged.wrong_subnet);
    assert_eq!(
        merged.serial.as_deref(),
        Some("SN-1"),
        "SADP's details first"
    );
    assert_eq!(
        merged.gateway.as_deref(),
        Some("192.168.1.1"),
        "completed by the other"
    );

    // Both off the network: one result, under the first address heard.
    let other = results
        .candidates
        .iter()
        .find(|c| c.mac.as_deref() == Some("00:12:31:00:00:09"))
        .expect("merged device");
    assert!(other.wrong_subnet);
    let mut how = other.found_by.clone();
    how.sort_unstable();
    assert_eq!(how, ["dahua", "xiongmai"]);
    assert!(["10.1.1.5", "10.1.1.6"].contains(&other.address.as_str()));
}

#[test]
fn claims_merge_a_device_by_address_or_mac_and_stay_bounded() {
    let mut claims = Claims::default();
    let a = Ipv4Addr::new(192, 0, 0, 64);
    let b = Ipv4Addr::new(169, 254, 1, 2);
    let (first, _) = claims.claim(a, Some("bc:ba:c2:01:02:03")).expect("claim");
    let (same_mac, _) = claims.claim(b, Some("bc:ba:c2:01:02:03")).expect("claim");
    let (same_address, _) = claims.claim(a, None).expect("claim");
    assert_eq!(first, same_mac);
    assert_eq!(first, same_address);
    assert!(
        claims.knows(b),
        "the second address points at the same device"
    );
    let (other, _) = claims
        .claim(Ipv4Addr::new(10, 0, 0, 1), Some("bc:ba:c2:09:09:09"))
        .expect("claim");
    assert_ne!(first, other);
    for n in 0..(MAX_CANDIDATES as u32 * 2) {
        let _ = claims.claim(Ipv4Addr::from(0x0A01_0000 + n), None);
    }
    assert_eq!(claims.by_id.len(), MAX_CANDIDATES);
}

fn onvif_probe() -> ProbeMatch {
    ProbeMatch {
        endpoint_reference: Some("urn:uuid:off-subnet".into()),
        device_urls: vec!["http://192.0.0.64/onvif/device_service".into()],
        name: Some("Porch".into()),
        hardware: None,
        manufacturer: None,
        video: true,
    }
}

#[test]
fn an_onvif_reply_from_another_subnet_is_kept_but_never_contacted() {
    let plan = Plan {
        local_nets: vec![Ipv4Net::new(RECORDER, 24)],
        ..interface_plan(RECORDER, 24)
    };
    let mut claims = Claims::default();
    let (candidate, ask) = admit(
        Heard::Onvif(Ipv4Addr::new(192, 0, 0, 64), onvif_probe()),
        &plan,
        &Ports::NONE,
        &mut claims,
    )
    .expect("kept");
    assert!(!ask, "not asked who it is");
    assert!(candidate.outside_network);
    assert!(candidate.device_urls.is_empty(), "its XAddrs are not used");
    let shown = present(&candidate, &[]);
    assert!(shown.wrong_subnet);
    assert_eq!(shown.found_by, ["onvif"]);
    assert_eq!(shown.name.as_deref(), Some("Porch"));
    assert_eq!(shown.recorder_network.as_deref(), Some("192.168.50.10/24"));
    // No maker's protocol found it: NeuroWatch cannot change its address.
    assert_eq!(shown.ip_fix_support, None);
    assert!(
        shown
            .note
            .as_deref()
            .is_some_and(|n| n.contains("with its maker's tool or web page")),
        "{shown:?}"
    );
    assert!(refusal(&candidate).is_some());

    // On the recorder's network: asked who it is, as before.
    let (inside, ask) = admit(
        Heard::Onvif(Ipv4Addr::new(192, 168, 50, 64), onvif_probe()),
        &plan,
        &Ports::NONE,
        &mut claims,
    )
    .expect("kept");
    assert!(ask && !inside.outside_network);
    // Special addresses are nobody's.
    assert!(admit(
        Heard::Onvif(Ipv4Addr::new(224, 0, 0, 9), onvif_probe()),
        &plan,
        &Ports::NONE,
        &mut claims,
    )
    .is_none());
}

#[test]
fn a_typed_range_ignores_devices_on_this_computers_other_networks() {
    // A typed range on no local interface; the computer is on 192.168.50.0/24.
    let hosts = HostSet::parse("10.20.0.0/24").expect("hosts");
    let plan = Plan {
        label: hosts.label(),
        multicast_from: None,
        recorder: None,
        local_nets: vec![Ipv4Net::new(RECORDER, 24)],
        accept: hosts.clone(),
        unicast: hosts,
    };
    assert_eq!(plan.place(Ipv4Addr::new(10, 20, 0, 5)), Placement::Inside);
    assert_eq!(
        plan.place(Ipv4Addr::new(192, 168, 50, 5)),
        Placement::Ignored
    );
    assert_eq!(
        plan.place(Ipv4Addr::new(192, 0, 0, 64)),
        Placement::WrongSubnet
    );
    assert_eq!(
        plan.place(Ipv4Addr::new(169, 254, 3, 4)),
        Placement::WrongSubnet
    );
    assert_eq!(plan.place(Ipv4Addr::UNSPECIFIED), Placement::Ignored);
    assert_eq!(plan.place(Ipv4Addr::LOCALHOST), Placement::Ignored);
}

#[test]
fn each_makers_search_goes_to_its_group_and_the_broadcast_address() {
    assert_eq!(
        Ports::REAL.sadp,
        Some(SocketAddr::from((Ipv4Addr::new(239, 255, 255, 250), 37020)))
    );
    assert_eq!(
        Ports::REAL.dahua,
        Some(SocketAddr::from((Ipv4Addr::new(239, 255, 255, 251), 37810)))
    );
    assert_eq!(
        Ports::REAL.xiongmai,
        Some(SocketAddr::from((Ipv4Addr::BROADCAST, 34569)))
    );
    assert_eq!(
        (
            Ports::REAL.sadp_listen,
            Ports::REAL.dahua_listen,
            Ports::REAL.xiongmai_listen
        ),
        (Some(37020), Some(37810), Some(34569))
    );
    let broadcast = Ports::REAL.broadcast;
    assert!(broadcast, "the real ports also use the broadcast address");
    for target in [Ports::REAL.sadp, Ports::REAL.dahua, Ports::REAL.xiongmai]
        .into_iter()
        .flatten()
    {
        assert!(is_link_target(&target), "{target}: only on a local network");
    }
    assert!(!is_link_target(&SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        37020
    ))));
}

#[test]
fn merging_by_mac_keeps_the_reachable_address_and_never_contacts_the_other() {
    let outside = sadp_candidate(
        "c".into(),
        Ipv4Addr::new(192, 0, 0, 64),
        SadpDevice {
            mac: Some("bc:ba:c2:01:02:03".into()),
            ..SadpDevice::default()
        },
        true,
    );
    let mut inside = xiongmai_candidate(
        "c".into(),
        Ipv4Addr::new(192, 168, 50, 30),
        XmDevice::default(),
        false,
    );
    inside.device_urls = vec!["http://192.168.50.30/onvif/device_service".into()];
    let merged = merge(outside.clone(), inside);
    assert_eq!(merged.address, Ipv4Addr::new(192, 168, 50, 30));
    assert!(!merged.outside_network);
    let both_out = merge(
        outside,
        xiongmai_candidate(
            "c".into(),
            Ipv4Addr::new(169, 254, 1, 1),
            XmDevice::default(),
            true,
        ),
    );
    assert!(both_out.outside_network);
    assert!(both_out.device_urls.is_empty());
}
