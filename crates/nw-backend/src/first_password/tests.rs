//! Fake new cameras on loopback that read what they are sent as a camera
//! does: the password counts only when it decrypts.

use std::sync::atomic::AtomicUsize;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::discovery::setup::crypto::{aes128_encrypt, encrypt_to_public_key_der};

const IP: Ipv4Addr = Ipv4Addr::LOCALHOST;
const MAC: &str = "bc:ba:c2:01:02:03";
const PASSWORD: &str = "Garden-7tree";
const RANDOM: &str = "00112233445566778899aabbccddeeff";

impl Config {
    pub(crate) fn for_test() -> Self {
        Self {
            sadp_port: 9,
            web_ports: Some((9, 9)),
            real_network: false,
            answer: Duration::from_millis(400),
            confirm: Duration::from_millis(1500),
            poll: Duration::from_millis(40),
        }
    }
}

/// How a fake camera takes the password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manner {
    Takes,
    /// Takes it, but its answer is lost.
    TakesSilently,
    /// Takes it, says so and is gone (restarting).
    TakesAndLeaves,
    Refuses,
    /// Neither takes it nor answers.
    Ignores,
    /// Has no such interface.
    NoInterface,
    /// Answers with something else.
    Garbage,
    /// Another new camera answers at the same address.
    Twin,
}

struct Camera {
    /// The password it has.
    has: Arc<Mutex<Option<String>>>,
    /// Requests that carried a password.
    asked: Arc<AtomicUsize>,
    config: Config,
}

impl Camera {
    fn password(&self) -> Option<String> {
        self.has.lock().unwrap().clone()
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn jobs(&self) -> FirstPassword {
        FirstPassword::with(self.config.clone())
    }
}

fn sadp_answer(mac: &str, activated: bool) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ProbeMatch><Types>inquiry</Types>\
         <DeviceDescription>DS-2CD2143G2-I</DeviceDescription><MAC>{}</MAC>\
         <IPv4Address>127.0.0.1</IPv4Address><HttpPort>80</HttpPort>\
         <Activated>{activated}</Activated></ProbeMatch>",
        mac.replace(':', "-")
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let to = text.get(from..)?.find(end)? + from;
    text.get(from..to)
}

/// The password in an activation request, when it was encrypted right.
fn activation_password(body: &str) -> Option<String> {
    let sent = between(body, "<password>", "</password>")?;
    let sent = String::from_utf8(STANDARD.decode(sent).ok()?).ok()?;
    let key: [u8; 16] = hikvision::unhex(RANDOM)?.try_into().ok()?;
    let check: [u8; 16] = RANDOM.as_bytes().get(..16)?.try_into().ok()?;
    let (first, second) = sent.split_at(32);
    if first != hex(&aes128_encrypt(&key, &check, 10)?) {
        return None;
    }
    // One block: found by encrypting the only password the tests use.
    [PASSWORD, "Garden-7tree16ch"]
        .into_iter()
        .find_map(|known| {
            let mut block = [0u8; 16];
            block
                .get_mut(..known.len())?
                .copy_from_slice(known.as_bytes());
            (second == hex(&aes128_encrypt(&key, &block, 10)?)).then(|| known.to_owned())
        })
}

async fn hikvision_camera(manner: Manner) -> Camera {
    let has = Arc::new(Mutex::new(None::<String>));
    let asked = Arc::new(AtomicUsize::new(0));
    let udp = UdpSocket::bind((IP, 0)).await.unwrap();
    let tcp = TcpListener::bind((IP, 0)).await.unwrap();
    let mut config = Config::for_test();
    config.sadp_port = udp.local_addr().unwrap().port();
    config.web_ports = Some((tcp.local_addr().unwrap().port(), 9));
    let state = Arc::clone(&has);
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = udp.recv_from(&mut buf).await {
            if !String::from_utf8_lossy(&buf[..n]).contains("inquiry") {
                continue;
            }
            let set = state.lock().unwrap().is_some();
            if set && manner == Manner::TakesAndLeaves {
                continue;
            }
            let _ = udp.send_to(sadp_answer(MAC, set).as_bytes(), from).await;
            if manner == Manner::Twin {
                let twin = sadp_answer("bc:ba:c2:01:02:04", false);
                let _ = udp.send_to(twin.as_bytes(), from).await;
            }
        }
    });
    let (state, count) = (Arc::clone(&has), Arc::clone(&asked));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = tcp.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let request = loop {
                let Ok(n @ 1..) = stream.read(&mut buf).await else {
                    break String::from_utf8_lossy(&raw).into_owned();
                };
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")?
                                .trim()
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0usize);
                    if body.len() >= length {
                        break text;
                    }
                }
            };
            let set = state.lock().unwrap().is_some();
            let (status, body) = if manner == Manner::NoInterface {
                (
                    "404 Not Found",
                    "<!DOCTYPE html><html><body>404<br></body></html>".into(),
                )
            } else if request.starts_with("GET /SDK/activateStatus ") {
                ("200 OK", format!("<?xml version=\"1.0\"?>\n<ActivateStatus xmlns=\"http://www.hikvision.com/ver20/XMLSchema\"><Activated>{set}</Activated></ActivateStatus>"))
            } else if request.starts_with("POST /ISAPI/Security/challenge ") {
                let modulus = between(&request, "<key>", "</key>").unwrap();
                let modulus = String::from_utf8(STANDARD.decode(modulus).unwrap()).unwrap();
                assert_eq!(modulus.len(), 256, "1024 bits as lower-case hex");
                let mut der = vec![0x30, 0x81, 0x89, 0x02, 0x81, 0x81, 0x00];
                der.extend(hikvision::unhex(&modulus).unwrap());
                der.extend([0x02, 0x03, 0x01, 0x00, 0x01]);
                let answer = encrypt_to_public_key_der(&der, RANDOM.as_bytes()).unwrap();
                let key = if manner == Manner::Garbage {
                    "bm90IGhleA==".into()
                } else {
                    STANDARD.encode(hex(&answer))
                };
                (
                    "200 OK",
                    format!("<Challenge xmlns=\"x\"><key>{key}</key></Challenge>"),
                )
            } else if request.starts_with("PUT /ISAPI/System/activate ") {
                count.fetch_add(1, Ordering::SeqCst);
                let password = activation_password(&request);
                assert!(password.is_some(), "encrypted as a camera reads it");
                match manner {
                    Manner::Refuses => ("403 Forbidden", "<ResponseStatus><statusCode>4</statusCode><statusString>Invalid Operation</statusString><subStatusCode>riskPassword</subStatusCode></ResponseStatus>".into()),
                    Manner::Ignores => continue,
                    _ => {
                        *state.lock().unwrap() = password;
                        if manner == Manner::TakesSilently {
                            continue;
                        }
                        ("200 OK", "<ResponseStatus><statusCode>1</statusCode><statusString>OK</statusString></ResponseStatus>".into())
                    }
                }
            } else {
                panic!("unexpected request");
            };
            let _ = stream
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
        }
    });
    Camera { has, asked, config }
}

/// A camera that takes its password over SADP and has no web page (EZVIZ).
async fn sadp_camera(manner: Manner) -> Camera {
    let has = Arc::new(Mutex::new(None::<String>));
    let asked = Arc::new(AtomicUsize::new(0));
    let udp = UdpSocket::bind((IP, 0)).await.unwrap();
    let mut config = Config::for_test();
    config.sadp_port = udp.local_addr().unwrap().port();
    let (state, count) = (Arc::clone(&has), Arc::clone(&asked));
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        // A new code for each request; only the last one counts.
        let mut random = [0u8; 32];
        while let Ok((n, from)) = udp.recv_from(&mut buf).await {
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            let uuid = between(&text, "<Uuid>", "</Uuid>").unwrap();
            let types = between(&text, "<Types>", "</Types>").unwrap();
            let set = state.lock().unwrap().is_some();
            let mine = between(&text, "<MAC>", "</MAC>") == Some("bc-ba-c2-01-02-03");
            let answer = match types {
                "inquiry" if set && manner == Manner::TakesAndLeaves => continue,
                "inquiry" => {
                    let _ = udp.send_to(sadp_answer(MAC, set).as_bytes(), from).await;
                    if manner == Manner::Twin {
                        let twin = sadp_answer("bc:ba:c2:01:02:04", false);
                        let _ = udp.send_to(twin.as_bytes(), from).await;
                    }
                    continue;
                }
                "exchangecode" if !mine || manner == Manner::NoInterface => continue,
                "exchangecode" => {
                    getrandom::getrandom(&mut random).unwrap();
                    let der = STANDARD
                        .decode(between(&text, "<Code>", "</Code>").unwrap())
                        .unwrap();
                    let short = if manner == Manner::Garbage { 16 } else { 32 };
                    let code = encrypt_to_public_key_der(&der, &random[..short]).unwrap();
                    format!(
                        "<Result>success</Result><Code>{}</Code>",
                        STANDARD.encode(code)
                    )
                }
                "activate" if mine => {
                    count.fetch_add(1, Ordering::SeqCst);
                    let sent = between(&text, "<Password>", "</Password>").unwrap();
                    let key: [u8; 16] = random[..16].try_into().unwrap();
                    let known = [PASSWORD, "Garden-7tree16ch"].into_iter().find(|known| {
                        let mut block = [0u8; 16];
                        block[..known.len()].copy_from_slice(known.as_bytes());
                        let mut whole = aes128_encrypt(&key, &key, 10).unwrap().to_vec();
                        whole.extend(aes128_encrypt(&key, &block, 10).unwrap());
                        STANDARD.encode(whole) == sent
                    });
                    match manner {
                        Manner::Refuses => "<Result>riskPassword</Result>".into(),
                        Manner::Ignores => continue,
                        _ => {
                            let known = known.expect("encrypted as a camera reads it");
                            *state.lock().unwrap() = Some(known.into());
                            if manner == Manner::TakesSilently {
                                continue;
                            }
                            "<Result>success</Result>".into()
                        }
                    }
                }
                _ => continue,
            };
            let answer = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" ?><ProbeMatch><Uuid>{uuid}</Uuid><MAC>bc-ba-c2-01-02-03</MAC><Types>{types}</Types>{answer}</ProbeMatch>"
            );
            let _ = udp.send_to(answer.as_bytes(), from).await;
        }
    });
    Camera { has, asked, config }
}

/// The ways a password can go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sadp,
    Web,
}

const KINDS: [Kind; 2] = [Kind::Sadp, Kind::Web];

async fn camera(kind: Kind, manner: Manner) -> Camera {
    match kind {
        Kind::Sadp => sadp_camera(manner).await,
        Kind::Web => hikvision_camera(manner).await,
    }
}

fn request(family: Family, password: &str) -> Request {
    Request {
        family,
        address: IP,
        mac: MAC.to_uppercase().replace(':', "-"),
        password: Zeroizing::new(password.into()),
    }
}

async fn ended(jobs: &FirstPassword, id: &str) -> Status {
    for _ in 0..600 {
        let status = jobs.status(id).expect("kept");
        assert!(!format!("{status:?}").contains(PASSWORD));
        if status.state != State::Running {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the job never ended");
}

#[tokio::test]
async fn a_new_camera_gets_its_password_once() {
    for kind in KINDS {
        let family = Family::Hikvision;
        let camera = camera(kind, Manner::Takes).await;
        let jobs = camera.jobs();
        let plan = jobs.plan(family, IP, MAC).await;
        assert!(plan.can_set, "{kind:?} {plan:?}");
        assert_eq!(camera.asked(), 0, "a plan sends no password");
        let status = jobs.start(request(family, PASSWORD)).expect("started");
        assert!(!status.sent);
        let status = ended(&jobs, &status.job_id).await;
        assert_eq!(status.state, State::Succeeded, "{kind:?} {status:?}");
        assert!(status.sent);
        assert_eq!(camera.password().as_deref(), Some(PASSWORD));
        assert_eq!(camera.asked(), 1);
        // It has one now: never another.
        let plan = jobs.plan(family, IP, MAC).await;
        assert_eq!(plan.reason, Some(Reason::AlreadySet));
        let status = jobs
            .start(request(family, "Another-1word"))
            .expect("started");
        let status = ended(&jobs, &status.job_id).await;
        assert_eq!((status.state, status.sent), (State::Failed, false));
        assert_eq!(camera.password().as_deref(), Some(PASSWORD));
        assert_eq!(camera.asked(), 1);
    }
}

#[tokio::test]
async fn the_longest_hikvision_password_fits() {
    let camera = hikvision_camera(Manner::Takes).await;
    let jobs = camera.jobs();
    let id = jobs
        .start(request(Family::Hikvision, "Garden-7tree16ch"))
        .unwrap()
        .job_id;
    assert_eq!(ended(&jobs, &id).await.state, State::Succeeded);
    assert_eq!(camera.password().as_deref(), Some("Garden-7tree16ch"));
}

/// What Hikvision's SADP tool 3.1.3.2 sent for this password to a
/// camera that had given it these 32 random bytes.
#[test]
fn the_password_is_encrypted_as_hikvisions_own_tool_does() {
    let random =
        hikvision::unhex("21E32251190F44A3F57AC32193231218CF4D7115AFA01A4C9241022265999204");
    assert_eq!(
        sadp::encrypted(&random.unwrap(), "Garden-7tree").as_deref(),
        Some("U+NkQr0HDWaFDWt5sXKYM3HXKkFEjWlSmHQMHF7/Pds=")
    );
}

#[tokio::test]
async fn sadp_reaches_the_right_one_of_two_cameras_at_one_address() {
    let camera = sadp_camera(Manner::Twin).await;
    let jobs = camera.jobs();
    let id = jobs
        .start(request(Family::Hikvision, PASSWORD))
        .unwrap()
        .job_id;
    let status = ended(&jobs, &id).await;
    assert_eq!(status.state, State::Succeeded, "{status:?}");
    assert_eq!(camera.password().as_deref(), Some(PASSWORD));
    // The other one never gave a code, so it is never sent anything.
    let plan = jobs.plan(Family::Hikvision, IP, "bc:ba:c2:01:02:04").await;
    assert_eq!(plan.reason, Some(Reason::SharedAddress));
    assert_eq!(camera.asked(), 1);
}

#[tokio::test]
async fn what_became_of_the_password_is_told_truly() {
    for kind in KINDS {
        let family = Family::Hikvision;
        for (manner, state, has) in [
            // The answer was lost, but the camera says it has one.
            (Manner::TakesSilently, State::Succeeded, true),
            (Manner::TakesAndLeaves, State::Succeeded, true),
            (Manner::Refuses, State::Failed, false),
            (Manner::Ignores, State::Failed, false),
        ] {
            let camera = camera(kind, manner).await;
            let jobs = camera.jobs();
            let id = jobs.start(request(family, PASSWORD)).unwrap().job_id;
            let status = ended(&jobs, &id).await;
            assert_eq!(status.state, state, "{kind:?} {manner:?} {status:?}");
            assert!(status.sent, "{kind:?} {manner:?}");
            assert_eq!(camera.password().is_some(), has, "{kind:?} {manner:?}");
            assert_eq!(camera.asked(), 1, "never sent twice: {kind:?} {manner:?}");
            if manner == Manner::Refuses {
                assert!(status.message.contains("riskPassword"), "{status:?}");
            }
        }
    }
}

#[tokio::test]
async fn silent_after_sending_is_never_called_a_failure() {
    let mut camera = hikvision_camera(Manner::TakesAndLeaves).await;
    camera.config.answer = Duration::from_millis(300);
    let exchange = Exchange::new(&camera.config, Family::Hikvision, IP, MAC);
    *camera.has.lock().unwrap() = Some("x".into());
    assert_eq!(exchange.settle(None, Sent::Unclear).await, Outcome::Unsure);
    assert_eq!(
        exchange.settle(None, Sent::Accepted).await,
        Outcome::SetNotSeen
    );
    assert!(Outcome::Unsure.message().contains("Keep the password"));
}

#[tokio::test]
async fn nothing_is_sent_to_a_camera_that_cannot_take_it() {
    for kind in KINDS {
        let family = Family::Hikvision;
        for (manner, web) in [
            (Manner::NoInterface, Reason::NoWebInterface),
            (Manner::Garbage, Reason::OtherEncryption),
        ] {
            let camera = camera(kind, manner).await;
            let jobs = camera.jobs();
            let id = jobs.start(request(family, PASSWORD)).unwrap().job_id;
            let status = ended(&jobs, &id).await;
            let reason = match kind {
                // Without SADP's answer it is tried on the web, and has none.
                Kind::Sadp => Reason::NoWebInterface,
                Kind::Web => web,
            };
            assert_eq!(status.state, State::Failed, "{kind:?} {manner:?}");
            assert!(
                status.message.contains(reason.text()),
                "{kind:?} {manner:?} {status:?}"
            );
            assert!(!status.sent);
            assert_eq!(camera.asked(), 0);
        }
    }
}

#[tokio::test]
async fn another_or_a_silent_device_is_left_alone() {
    for kind in KINDS {
        let family = Family::Hikvision;
        let camera = camera(kind, Manner::Takes).await;
        let jobs = camera.jobs();
        let plan = jobs.plan(family, IP, "bc:ba:c2:01:02:04").await;
        assert_eq!(plan.reason, Some(Reason::OtherDevice), "{kind:?}");
        let mut other = request(family, PASSWORD);
        other.mac = "bc:ba:c2:01:02:04".into();
        let id = jobs.start(other).unwrap().job_id;
        assert_eq!(ended(&jobs, &id).await.state, State::Failed);
        assert_eq!(camera.asked(), 0);
        let nobody = FirstPassword::with(Config::for_test());
        let plan = nobody.plan(family, IP, MAC).await;
        assert_eq!(plan.reason, Some(Reason::NoAnswer), "{kind:?}");
    }
}

#[tokio::test]
async fn two_new_cameras_at_one_address_are_left_alone() {
    let camera = hikvision_camera(Manner::Twin).await;
    let jobs = camera.jobs();
    for mac in [MAC, "bc:ba:c2:01:02:04"] {
        let plan = jobs.plan(Family::Hikvision, IP, mac).await;
        assert_eq!(plan.reason, Some(Reason::SharedAddress), "{mac}");
    }
    let id = jobs
        .start(request(Family::Hikvision, PASSWORD))
        .unwrap()
        .job_id;
    let status = ended(&jobs, &id).await;
    assert_eq!((status.state, status.sent), (State::Failed, false));
    assert_eq!(camera.asked(), 0);
}

#[test]
fn an_address_on_no_network_of_this_recorder_is_not_reachable() {
    let mut config = Config::for_test();
    config.real_network = true;
    // Public, and private but on no network of any computer.
    for address in ["8.8.8.8", "192.0.2.7"] {
        let address = address.parse().unwrap();
        assert!(!Exchange::new(&config, Family::Hikvision, address, MAC).reachable());
    }
}

#[tokio::test]
async fn one_job_at_a_time_and_stopping_before_it_is_sent() {
    let mut camera = hikvision_camera(Manner::Takes).await;
    // Nobody answers SADP: the job waits.
    camera.config.sadp_port = 9;
    camera.config.answer = Duration::from_secs(20);
    let jobs = camera.jobs();
    let id = jobs
        .start(request(Family::Hikvision, PASSWORD))
        .unwrap()
        .job_id;
    assert!(jobs.start(request(Family::Hikvision, PASSWORD)).is_err());
    assert!(jobs.cancel(&id));
    let status = ended(&jobs, &id).await;
    assert_eq!((status.state, status.sent), (State::Cancelled, false));
    assert_eq!(camera.asked(), 0);
    assert!(
        jobs.start(request(Family::Hikvision, PASSWORD)).is_ok(),
        "free again"
    );
    assert!(!jobs.cancel("unknown"));
}

#[test]
fn passwords_are_checked_before_anything_is_sent() {
    let ok = |family, password: &str| password_problem(family, password).is_none();
    let family = Family::Hikvision;
    for good in ["Garden-7tree", "garden77", "Gar&den;7"] {
        assert!(ok(family, good), "{good}");
    }
    for bad in [
        "",
        "Ab1-",
        "alllowercase",
        "12345678",
        "Garden 7tree",
        "Gärten-7baum",
        "myAdmin-77",
        "tab\there77",
        "Garden-7tree-long",
    ] {
        assert!(!ok(family, bad), "{bad}");
    }
}

#[test]
fn a_password_shows_nowhere() {
    let request = request(Family::Hikvision, PASSWORD);
    assert!(!format!("{request:?}").contains(PASSWORD));
    assert_eq!(shown(&format!("bad\n{PASSWORD}"), PASSWORD), "bad…");
}
