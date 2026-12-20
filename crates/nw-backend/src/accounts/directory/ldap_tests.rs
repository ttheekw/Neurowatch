//! The LDAP client against a small in-process directory server: plain,
//! LDAPS and StartTLS connections, binds, searches and malformed answers.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::accounts::directory::ber::{self, Element, APPLICATION, CONTEXT};
use crate::accounts::directory::{DirectoryClient, GroupMapping};
use crate::accounts::Role;

const SERVICE_DN: &str = "CN=svc-nw,OU=Service,DC=example,DC=com";
const SERVICE_PW: &str = "service-pass";

#[derive(Clone)]
struct User {
    dn: &'static str,
    sam: &'static str,
    upn: &'static str,
    password: &'static str,
    groups: Vec<&'static str>,
    nested: Vec<&'static str>,
    uac: u32,
}

fn users() -> Vec<User> {
    vec![
        User {
            dn: "CN=Ann Lee,OU=Staff,DC=example,DC=com",
            sam: "ann",
            upn: "ann@example.com",
            password: "ann-pass",
            groups: vec!["CN=Guards,OU=Groups,DC=example,DC=com"],
            nested: vec!["CN=Site Staff,OU=Groups,DC=example,DC=com"],
            uac: 512,
        },
        User {
            dn: "CN=Bob Old,OU=Staff,DC=example,DC=com",
            sam: "bob",
            upn: "bob@example.com",
            password: "bob-pass",
            groups: vec!["CN=Guards,OU=Groups,DC=example,DC=com"],
            nested: vec![],
            uac: 514,
        },
        // Two entries share this mail-style name.
        User {
            dn: "CN=Twin One,OU=Staff,DC=example,DC=com",
            sam: "twin1",
            upn: "twin@example.com",
            password: "twin-pass",
            groups: vec![],
            nested: vec![],
            uac: 512,
        },
        User {
            dn: "CN=Twin Two,OU=Staff,DC=example,DC=com",
            sam: "twin2",
            upn: "twin@example.com",
            password: "twin-pass",
            groups: vec![],
            nested: vec![],
            uac: 512,
        },
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Plain,
    Ldaps,
    StartTls,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// Answer the first request with an empty sequence.
    EmptyMessage,
    /// Answer with elements nested far too deep.
    DeepNesting,
    /// Announce a message of four gigabytes.
    Oversized,
    /// A bind answer whose result code is text.
    TextResultCode,
    /// Bytes right after the StartTLS answer, before the handshake.
    InjectAfterStartTls,
}

/// What the server saw: binds (DN, whether a password was given).
type Seen = Arc<Mutex<Vec<(String, bool)>>>;

struct Server {
    port: u16,
    seen: Seen,
    fingerprint: String,
    ca_pem: String,
}

/// A certificate authority and a server certificate it signed for
/// `localhost`.
struct Certificates {
    ca_pem: String,
    leaf: rcgen::Certificate,
    leaf_key: rcgen::KeyPair,
}

fn certificates() -> Certificates {
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &ca, &ca_key)
        .unwrap();
    Certificates {
        ca_pem: ca.pem(),
        leaf,
        leaf_key,
    }
}

fn tls_config(certificates: &Certificates) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        certificates.leaf_key.serialize_der(),
    ));
    Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificates.leaf.der().clone()], key)
            .unwrap(),
    )
}

async fn serve(mode: Mode, fault: Fault) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let certificates = certificates();
    let fingerprint = crate::camera_tls::fingerprint(certificates.leaf.der());
    let ca_pem = certificates.ca_pem.clone();
    let tls = tls_config(&certificates);
    let seen: Seen = Arc::default();
    let seen_by_server = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let tls = Arc::clone(&tls);
            let seen = Arc::clone(&seen_by_server);
            tokio::spawn(async move {
                match mode {
                    Mode::Plain => session(Box::new(tcp), seen, fault, None).await,
                    Mode::StartTls => session(Box::new(tcp), seen, fault, Some(tls)).await,
                    Mode::Ldaps => {
                        if let Ok(stream) = tokio_rustls::TlsAcceptor::from(tls).accept(tcp).await {
                            session(Box::new(stream), seen, fault, None).await;
                        }
                    }
                }
            });
        }
    });
    Server {
        port,
        seen,
        fingerprint,
        ca_pem,
    }
}

async fn read_message<S: AsyncRead + Unpin>(io: &mut S, buffer: &mut Vec<u8>) -> Option<Element> {
    loop {
        if let Ok(len) = ber::frame_len(buffer, 1 << 20) {
            if buffer.len() >= len {
                let frame: Vec<u8> = buffer.drain(..len).collect();
                return ber::read(&frame).ok().map(|(e, _)| e);
            }
        }
        let mut chunk = [0_u8; 4096];
        let n = io.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}

fn reply(id: i64, op: Vec<u8>) -> Vec<u8> {
    ber::sequence(&[ber::integer(id), op])
}

fn result(app: u8, code: i64, text: &str) -> Vec<u8> {
    ber::tlv(
        APPLICATION,
        true,
        app,
        &[
            ber::enumerated(code),
            ber::octets(b""),
            ber::octets(text.as_bytes()),
        ]
        .concat(),
    )
}

/// Equality assertions, presence tests and in-chain DNs of a filter.
#[derive(Default)]
struct Asked {
    equal: Vec<(String, String)>,
    present: Vec<String>,
    in_chain: Vec<String>,
}

fn walk(filter: &Element, asked: &mut Asked) {
    match (filter.class, filter.number) {
        (CONTEXT, 0..=2) => {
            for child in filter.children().unwrap_or_default() {
                walk(child, asked);
            }
        }
        (CONTEXT, 3) => {
            let parts = filter.children().unwrap();
            asked.equal.push((
                parts[0].text().unwrap().to_lowercase(),
                parts[1].text().unwrap(),
            ));
        }
        (CONTEXT, 4) | (CONTEXT, 7) => {
            let name = match filter.children() {
                Some(parts) => parts[0].text().unwrap(),
                None => filter.text().unwrap(),
            };
            asked.present.push(name.to_lowercase());
        }
        (CONTEXT, 9) => {
            let parts = filter.children().unwrap();
            let value = parts.iter().find(|p| p.is(CONTEXT, 3)).unwrap();
            asked.in_chain.push(value.text().unwrap());
        }
        _ => {}
    }
}

fn entry(dn: &str, attributes: &[(&str, Vec<String>)]) -> Vec<u8> {
    let list: Vec<Vec<u8>> = attributes
        .iter()
        .map(|(name, values)| {
            let values: Vec<u8> = values
                .iter()
                .flat_map(|v| ber::octets(v.as_bytes()))
                .collect();
            ber::sequence(&[
                ber::octets(name.as_bytes()),
                ber::tlv(ber::UNIVERSAL, true, ber::SET, &values),
            ])
        })
        .collect();
    ber::tlv(
        APPLICATION,
        true,
        4,
        &[ber::octets(dn.as_bytes()), ber::sequence(&list)].concat(),
    )
}

/// A connection the fake server talks on: TCP, or TLS over it.
trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn session(
    io: Box<dyn Io>,
    seen: Seen,
    fault: Fault,
    starttls: Option<Arc<rustls::ServerConfig>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(talk(io, seen, fault, starttls))
}

async fn talk(
    mut io: Box<dyn Io>,
    seen: Seen,
    fault: Fault,
    starttls: Option<Arc<rustls::ServerConfig>>,
) {
    let mut buffer = Vec::new();
    let mut service = false;
    let mut first = true;
    while let Some(message) = read_message(&mut io, &mut buffer).await {
        let parts = message.children().unwrap();
        let id = parts[0].integer().unwrap();
        let op = &parts[1];
        if first {
            first = false;
            let broken: Option<Vec<u8>> = match fault {
                Fault::EmptyMessage => Some(vec![0x30, 0x00]),
                Fault::DeepNesting => {
                    let mut nested = ber::octets(b"x");
                    for _ in 0..40 {
                        nested = ber::sequence(&[nested]);
                    }
                    Some(nested)
                }
                Fault::Oversized => Some(vec![0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 0x02]),
                Fault::TextResultCode => Some(reply(
                    id,
                    ber::tlv(
                        APPLICATION,
                        true,
                        1,
                        &[ber::octets(b"zero"), ber::octets(b""), ber::octets(b"")].concat(),
                    ),
                )),
                _ => None,
            };
            if let Some(bytes) = broken {
                let _ = io.write_all(&bytes).await;
                let _ = io.flush().await;
                continue;
            }
        }
        if op.is(APPLICATION, 23) {
            // StartTLS: answer, then the handshake on the same connection.
            let mut answer = reply(id, result(24, 0, ""));
            if fault == Fault::InjectAfterStartTls {
                answer.extend(reply(99, result(1, 0, "")));
            }
            io.write_all(&answer).await.unwrap();
            let Some(config) = starttls.clone() else {
                return;
            };
            // Re-enter on the protected stream (no further StartTLS).
            let Ok(stream) = tokio_rustls::TlsAcceptor::from(config).accept(io).await else {
                return;
            };
            session(Box::new(stream), seen, Fault::None, None).await;
            return;
        }
        if op.is(APPLICATION, 2) {
            return;
        }
        if op.is(APPLICATION, 0) {
            let bind = op.children().unwrap();
            let dn = bind[1].text().unwrap();
            let password = bind[2].text().unwrap();
            seen.lock()
                .unwrap()
                .push((dn.clone(), !password.is_empty()));
            let code = if password.is_empty() {
                // Like many servers: an empty password is an anonymous bind.
                0
            } else if dn == SERVICE_DN && password == SERVICE_PW {
                service = true;
                0
            } else if let Some(user) = users().into_iter().find(|u| u.dn == dn) {
                if user.uac & 2 != 0 {
                    io.write_all(&reply(
                        id,
                        result(1, 49, "80090308: LdapErr: DSID-0C09044E, data 533, v4563"),
                    ))
                    .await
                    .unwrap();
                    continue;
                }
                if user.password == password {
                    0
                } else {
                    49
                }
            } else {
                49
            };
            io.write_all(&reply(id, result(1, code, ""))).await.unwrap();
            continue;
        }
        if op.is(APPLICATION, 3) {
            if !service {
                io.write_all(&reply(id, result(5, 50, "bind first")))
                    .await
                    .unwrap();
                continue;
            }
            let search = op.children().unwrap();
            let base = search[0].text().unwrap();
            let limit = search[3].integer().unwrap();
            if !base.to_lowercase().ends_with("dc=example,dc=com") {
                io.write_all(&reply(id, result(5, 32, "no such object")))
                    .await
                    .unwrap();
                continue;
            }
            let mut asked = Asked::default();
            walk(&search[6], &mut asked);
            let mut answers: Vec<Vec<u8>> = Vec::new();
            if let Some(member) = asked.in_chain.first() {
                for user in users().iter().filter(|u| u.dn.eq_ignore_ascii_case(member)) {
                    for group in user.groups.iter().chain(&user.nested) {
                        answers.push(entry(group, &[]));
                    }
                }
            } else {
                let named = |user: &User| {
                    asked
                        .present
                        .iter()
                        .any(|a| a == "samaccountname" || a == "userprincipalname")
                        || asked.equal.iter().any(|(attr, value)| {
                            (attr == "samaccountname" && value.eq_ignore_ascii_case(user.sam))
                                || (attr == "userprincipalname"
                                    && value.eq_ignore_ascii_case(user.upn))
                        })
                };
                for user in users().iter().filter(|u| named(u)) {
                    answers.push(entry(
                        user.dn,
                        &[
                            ("sAMAccountName", vec![user.sam.into()]),
                            ("userPrincipalName", vec![user.upn.into()]),
                            (
                                "memberOf",
                                user.groups.iter().map(|g| (*g).to_owned()).collect(),
                            ),
                            ("userAccountControl", vec![user.uac.to_string()]),
                        ],
                    ));
                }
            }
            let over = answers.len() as i64 > limit;
            for answer in answers.into_iter().take(limit as usize) {
                io.write_all(&reply(id, answer)).await.unwrap();
            }
            io.write_all(&reply(
                id,
                ber::tlv(
                    APPLICATION,
                    true,
                    19,
                    &ber::octets(b"ldap://other.example.com/"),
                ),
            ))
            .await
            .unwrap();
            io.write_all(&reply(id, result(5, if over { 4 } else { 0 }, "")))
                .await
                .unwrap();
        }
    }
}

fn config(server: &Server, mode: Mode) -> DirectoryConfig {
    let (url, starttls, allow) = match mode {
        Mode::Plain => (format!("ldap://127.0.0.1:{}", server.port), false, true),
        Mode::Ldaps => (format!("ldaps://localhost:{}", server.port), false, false),
        Mode::StartTls => (format!("ldap://localhost:{}", server.port), true, false),
    };
    DirectoryConfig {
        enabled: true,
        url,
        starttls,
        allow_insecure_ldap: allow,
        fingerprint: server.fingerprint.clone(),
        base_dn: "DC=example,DC=com".into(),
        bind_dn: SERVICE_DN.into(),
        mappings: vec![GroupMapping {
            group: "Guards".into(),
            role: Role::Viewer,
            cameras: vec![],
        }],
        ..DirectoryConfig::default()
    }
}

#[tokio::test]
async fn users_sign_in_over_plain_ldap_when_allowed() {
    let server = serve(Mode::Plain, Fault::None).await;
    let config = config(&server, Mode::Plain);
    let client = LdapDirectory;
    let ann = client
        .authenticate(&config, SERVICE_PW, "ann", "ann-pass")
        .await
        .unwrap();
    assert_eq!(ann.dn, "CN=Ann Lee,OU=Staff,DC=example,DC=com");
    assert_eq!(ann.login, "ann");
    assert_eq!(
        ann.groups,
        vec!["CN=Guards,OU=Groups,DC=example,DC=com".to_owned()]
    );
    assert!(!ann.disabled);
    // By user principal name too; the name on this recorder stays the same.
    let by_upn = client
        .authenticate(&config, SERVICE_PW, "ANN@example.com", "ann-pass")
        .await
        .unwrap();
    assert_eq!(by_upn.login, "ann");
    assert_eq!(
        client
            .authenticate(&config, SERVICE_PW, "ann", "wrong")
            .await,
        Err(DirectoryError::InvalidCredentials)
    );
    assert_eq!(
        client
            .authenticate(&config, SERVICE_PW, "nobody", "x-pass")
            .await,
        Err(DirectoryError::NotFound)
    );
    assert_eq!(
        client
            .authenticate(&config, SERVICE_PW, "twin@example.com", "twin-pass")
            .await,
        Err(DirectoryError::Ambiguous)
    );
    // Wrong service password.
    assert!(matches!(
        client
            .authenticate(&config, "nope", "ann", "ann-pass")
            .await,
        Err(DirectoryError::ServiceBind(_))
    ));
    // A base DN the server does not have.
    let elsewhere = DirectoryConfig {
        base_dn: "DC=other,DC=org".into(),
        ..config.clone()
    };
    assert!(matches!(
        client.lookup(&elsewhere, SERVICE_PW, "ann").await,
        Err(DirectoryError::Settings(_))
    ));
}

#[tokio::test]
async fn an_empty_password_never_reaches_the_server_even_though_it_would_be_accepted() {
    let server = serve(Mode::Plain, Fault::None).await;
    let config = config(&server, Mode::Plain);
    assert_eq!(
        LdapDirectory
            .authenticate(&config, SERVICE_PW, "ann", "")
            .await,
        Err(DirectoryError::InvalidCredentials)
    );
    assert!(server.seen.lock().unwrap().is_empty(), "nothing was sent");
    // Nor does a service account without a password.
    assert!(matches!(
        LdapDirectory.probe(&config, "").await,
        Err(DirectoryError::Settings(_))
    ));
    assert!(server
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|(_, with_password)| *with_password));
}

#[tokio::test]
async fn a_disabled_account_is_refused_before_its_password_is_tried() {
    let server = serve(Mode::Plain, Fault::None).await;
    let config = config(&server, Mode::Plain);
    assert_eq!(
        LdapDirectory
            .authenticate(&config, SERVICE_PW, "bob", "bob-pass")
            .await,
        Err(DirectoryError::Disabled)
    );
    let binds: Vec<String> = server
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(dn, _)| dn.clone())
        .collect();
    assert_eq!(
        binds,
        vec![SERVICE_DN.to_owned()],
        "only the service account bound"
    );
    let looked_up = LdapDirectory
        .lookup(&config, SERVICE_PW, "bob")
        .await
        .unwrap();
    assert!(looked_up.disabled);
}

#[tokio::test]
async fn injected_names_match_nobody() {
    let server = serve(Mode::Plain, Fault::None).await;
    let config = config(&server, Mode::Plain);
    // Unescaped, `*` would be a presence test matching everyone.
    for typed in ["*", "*)(sAMAccountName=*", "ann)(|(sAMAccountName=*"] {
        assert_eq!(
            LdapDirectory.lookup(&config, SERVICE_PW, typed).await,
            Err(DirectoryError::NotFound),
            "{typed}"
        );
    }
}

#[tokio::test]
async fn nested_groups_are_read_when_asked() {
    let server = serve(Mode::Plain, Fault::None).await;
    let config = DirectoryConfig {
        nested_groups: true,
        ..config(&server, Mode::Plain)
    };
    let ann = LdapDirectory
        .lookup(&config, SERVICE_PW, "ann")
        .await
        .unwrap();
    assert_eq!(
        ann.groups,
        vec![
            "CN=Guards,OU=Groups,DC=example,DC=com".to_owned(),
            "CN=Site Staff,OU=Groups,DC=example,DC=com".to_owned()
        ],
        "the direct group once, the nested one added"
    );
}

#[tokio::test]
async fn ldaps_trusts_the_pinned_certificate_only() {
    let server = serve(Mode::Ldaps, Fault::None).await;
    let pinned = config(&server, Mode::Ldaps);
    let ann = LdapDirectory
        .authenticate(&pinned, SERVICE_PW, "ann", "ann-pass")
        .await
        .unwrap();
    assert_eq!(ann.login, "ann");
    let other = certificates();
    let wrong = DirectoryConfig {
        fingerprint: crate::camera_tls::fingerprint(other.leaf.der()),
        ..pinned.clone()
    };
    let error = LdapDirectory.probe(&wrong, SERVICE_PW).await.unwrap_err();
    assert_eq!(
        error,
        DirectoryError::Tls(
            "The directory server's certificate does not match the fingerprint entered".into()
        )
    );
    // The public authorities do not know a self-signed certificate.
    let public = DirectoryConfig {
        fingerprint: String::new(),
        ..pinned.clone()
    };
    assert!(matches!(
        LdapDirectory.probe(&public, SERVICE_PW).await,
        Err(DirectoryError::Tls(_))
    ));
    assert!(
        server.seen.lock().unwrap().len() == 2,
        "nothing was sent over a refused connection"
    );
}

#[tokio::test]
async fn starttls_protects_the_connection_before_the_service_password() {
    let server = serve(Mode::StartTls, Fault::None).await;
    let path = std::env::temp_dir().join(format!("nw-ldap-ca-{}.pem", uuid::Uuid::new_v4()));
    std::fs::write(&path, &server.ca_pem).unwrap();
    let config = DirectoryConfig {
        fingerprint: String::new(),
        ca_file: path.display().to_string(),
        ..config(&server, Mode::StartTls)
    };
    // The server's certificate is signed by the authority in the CA file.
    let ann = LdapDirectory
        .authenticate(&config, SERVICE_PW, "ann", "ann-pass")
        .await
        .unwrap();
    assert_eq!(ann.login, "ann");
    // Another authority's file: refused before the service password is sent.
    let other = certificates();
    std::fs::write(&path, &other.ca_pem).unwrap();
    let error = LdapDirectory.probe(&config, SERVICE_PW).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("not signed by a trusted certificate authority"),
        "{error:?}"
    );
    // The certificate names `localhost`, not this address.
    std::fs::write(&path, &server.ca_pem).unwrap();
    let by_ip = DirectoryConfig {
        url: format!("ldap://127.0.0.1:{}", server.port),
        ..config.clone()
    };
    let error = LdapDirectory.probe(&by_ip, SERVICE_PW).await.unwrap_err();
    assert!(
        error.to_string().contains("does not name the address"),
        "{error:?}"
    );
    let binds: Vec<String> = server
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(dn, _)| dn.clone())
        .collect();
    assert_eq!(
        binds.len(),
        2,
        "service and user, only over the trusted connection"
    );
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn data_slipped_in_after_the_starttls_answer_is_refused() {
    let server = serve(Mode::StartTls, Fault::InjectAfterStartTls).await;
    let config = config(&server, Mode::StartTls);
    let error = LdapDirectory.probe(&config, SERVICE_PW).await.unwrap_err();
    assert!(matches!(error, DirectoryError::Protocol(_)), "{error:?}");
}

#[tokio::test]
async fn malformed_answers_are_errors_never_panics() {
    for fault in [
        Fault::EmptyMessage,
        Fault::DeepNesting,
        Fault::Oversized,
        Fault::TextResultCode,
    ] {
        let server = serve(Mode::Plain, fault).await;
        let config = config(&server, Mode::Plain);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            LdapDirectory.probe(&config, SERVICE_PW),
        )
        .await
        .expect("an answer, not a hang");
        assert!(
            matches!(outcome, Err(DirectoryError::Protocol(_))),
            "{outcome:?}"
        );
    }
}

#[tokio::test]
async fn an_unreachable_server_is_transient() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let config = DirectoryConfig {
        enabled: true,
        url: format!("ldap://127.0.0.1:{port}"),
        allow_insecure_ldap: true,
        base_dn: "DC=example,DC=com".into(),
        bind_dn: SERVICE_DN.into(),
        ..DirectoryConfig::default()
    };
    let error = LdapDirectory.probe(&config, SERVICE_PW).await.unwrap_err();
    assert!(matches!(error, DirectoryError::Unreachable(_)), "{error:?}");
    assert!(error.is_transient());
    // Plain ldap:// without the opt-in never connects.
    let refused = DirectoryConfig {
        allow_insecure_ldap: false,
        ..config
    };
    assert!(matches!(
        LdapDirectory.probe(&refused, SERVICE_PW).await,
        Err(DirectoryError::Settings(_))
    ));
}
