//! A sign-in provider for tests: HTTPS on 127.0.0.1 with a certificate from
//! a throwaway CA, serving discovery, JWKS, the token endpoint (with PKCE),
//! UserInfo and refresh, and signing real ID tokens. Switches in
//! [`Behaviour`] make it misbehave the ways real providers can.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::flow::challenge_of;
use super::jwt::testing::TestKey;
use super::provider::unix_now;

pub const CLIENT_ID: &str = "neurowatch-desktop";

/// How the provider answers; tests change it between requests.
pub struct Behaviour {
    /// Signs the ID tokens; its key is in the JWKS unless `hide_key`.
    pub key: TestKey,
    pub hide_key: bool,
    /// The subject and the claims of the next ID token (besides iss, aud,
    /// sub, iat, exp and nonce).
    pub subject: String,
    pub claims: Map<String, Value>,
    /// What UserInfo adds to `sub`.
    pub userinfo: Map<String, Value>,
    /// UserInfo answers this status instead (401, 503…).
    pub userinfo_status: Option<u16>,
    /// UserInfo says it is about someone else.
    pub userinfo_other_subject: bool,
    /// The token endpoint needs this client secret (Basic or in the form).
    pub client_secret: Option<String>,
    pub give_refresh_token: bool,
    /// A refresh gives a new ID token too.
    pub refresh_id_token: bool,
    /// A refresh is refused with this OAuth error (`invalid_grant`…).
    pub refresh_error: Option<String>,
    /// The token endpoint answers this HTTP status (a 503: an outage).
    pub token_status: Option<u16>,
    pub access_expires_in: u64,
    /// The next ID token is broken this way.
    pub wrong_nonce: bool,
    pub expired: bool,
    pub wrong_audience: bool,
    pub wrong_issuer: bool,
    pub not_yet_valid: bool,
    pub bad_signature: bool,
    /// The discovery document leaves out S256 / lists only `plain`.
    pub no_s256: bool,
}

impl Default for Behaviour {
    fn default() -> Self {
        Self {
            key: TestKey::rsa("rsa-1"),
            hide_key: false,
            subject: "sub-ann-0001".into(),
            claims: Map::new(),
            userinfo: Map::new(),
            userinfo_status: None,
            userinfo_other_subject: false,
            client_secret: None,
            give_refresh_token: true,
            refresh_id_token: false,
            refresh_error: None,
            token_status: None,
            access_expires_in: 3600,
            wrong_nonce: false,
            expired: false,
            wrong_audience: false,
            wrong_issuer: false,
            not_yet_valid: false,
            bad_signature: false,
            no_s256: false,
        }
    }
}

struct Grant {
    challenge: String,
    method: String,
    nonce: String,
    redirect_uri: String,
}

#[derive(Default)]
struct Store {
    codes: HashMap<String, Grant>,
    /// Access and refresh tokens given, and whose they are.
    access: HashMap<String, String>,
    refresh: HashMap<String, String>,
    /// Request paths, in order.
    seen: Vec<String>,
    /// The token endpoint's requests, decoded (secrets included: tests
    /// check what was sent).
    token_requests: Vec<HashMap<String, String>>,
    counter: u64,
}

/// A running mock provider. Dropping it stops it.
pub struct MockProvider {
    pub issuer: String,
    /// The server certificate's SHA-256 (to pin it).
    pub fingerprint: String,
    /// The CA that issued it, as PEM (for a CA file).
    pub ca_pem: String,
    pub behaviour: Arc<Mutex<Behaviour>>,
    store: Arc<Mutex<Store>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockProvider {
    pub async fn start() -> Self {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Test sign-in CA");
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        let cert = params.signed_by(&key, &ca, &ca_key).unwrap();
        let config = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone(), ca.der().clone()],
                tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!(
            "https://127.0.0.1:{}",
            listener.local_addr().unwrap().port()
        );
        let behaviour = Arc::new(Mutex::new(Behaviour::default()));
        let store = Arc::new(Mutex::new(Store::default()));
        let task = tokio::spawn({
            let issuer = issuer.clone();
            let behaviour = Arc::clone(&behaviour);
            let store = Arc::clone(&store);
            async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    let acceptor = acceptor.clone();
                    let issuer = issuer.clone();
                    let behaviour = Arc::clone(&behaviour);
                    let store = Arc::clone(&store);
                    tokio::spawn(async move {
                        let Ok(mut tls) = acceptor.accept(socket).await else {
                            return;
                        };
                        let Some(request) = read_request(&mut tls).await else {
                            return;
                        };
                        let (status, body) = answer(&issuer, &behaviour, &store, &request);
                        let reply = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tls.write_all(reply.as_bytes()).await;
                        let _ = tls.shutdown().await;
                    });
                }
            }
        });
        Self {
            issuer,
            fingerprint: crate::camera_tls::fingerprint(cert.der()),
            ca_pem: ca.pem(),
            behaviour,
            store,
            task,
        }
    }

    pub fn set(&self, change: impl FnOnce(&mut Behaviour)) {
        change(&mut self.behaviour.lock().unwrap());
    }

    /// The browser's part: "sign in" at `authorize_url` and give the
    /// address the provider sends the browser back to.
    pub fn authorize(&self, authorize_url: &str) -> String {
        let url = url::Url::parse(authorize_url).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], CLIENT_ID);
        let mut store = self.store.lock().unwrap();
        store.counter += 1;
        let code = format!("code-{}", store.counter);
        store.codes.insert(
            code.clone(),
            Grant {
                challenge: query["code_challenge"].clone(),
                method: query["code_challenge_method"].clone(),
                nonce: query["nonce"].clone(),
                redirect_uri: query["redirect_uri"].clone(),
            },
        );
        let mut back = url::Url::parse(&query["redirect_uri"]).unwrap();
        back.query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &query["state"]);
        back.into()
    }

    /// The request paths it was sent, in order.
    pub fn seen(&self) -> Vec<String> {
        self.store.lock().unwrap().seen.clone()
    }

    pub fn token_requests(&self) -> Vec<HashMap<String, String>> {
        self.store.lock().unwrap().token_requests.clone()
    }

    /// The provider forgets every token it gave (the user was removed or
    /// their sessions revoked there).
    pub fn revoke_all(&self) {
        let mut store = self.store.lock().unwrap();
        store.access.clear();
        store.refresh.clear();
    }

    /// A fresh ID token for `nonce`, as the token endpoint would give.
    pub fn id_token(&self, nonce: Option<&str>) -> String {
        id_token(&self.issuer, &self.behaviour.lock().unwrap(), nonce)
    }
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn read_request<S: AsyncReadExt + Unpin>(stream: &mut S) -> Option<Request> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..n]);
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let path = first.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buffer).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..n]);
    }
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn id_token(issuer: &str, b: &Behaviour, nonce: Option<&str>) -> String {
    let now = unix_now();
    let mut claims = json!({
        "iss": if b.wrong_issuer { "https://evil.example.com" } else { issuer },
        "aud": if b.wrong_audience { "someone-else" } else { CLIENT_ID },
        "sub": b.subject,
        "iat": now,
        "exp": if b.expired { now - 3600 } else { now + 300 },
    });
    if b.not_yet_valid {
        claims["nbf"] = json!(now + 3600);
    }
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(if b.wrong_nonce {
            "not-the-nonce"
        } else {
            nonce
        });
    }
    for (key, value) in &b.claims {
        claims[key] = value.clone();
    }
    if b.bad_signature {
        // Signed by a key the JWKS does not have, under the same key ID.
        let other = match b.key.alg {
            super::jwt::Alg::Es256 => TestKey::es256(&b.key.kid),
            _ => TestKey::ed25519(&b.key.kid),
        };
        let header = json!({"alg": b.key.alg.name(), "kid": b.key.kid});
        let good = b.key.sign_with_header(&header, &claims);
        let bad = other.sign(&claims);
        // The good header and claims with another signature.
        let (signed, _) = good.rsplit_once('.').unwrap();
        let (_, signature) = bad.rsplit_once('.').unwrap();
        return format!("{signed}.{signature}");
    }
    b.key.sign(&claims)
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn oauth_error(error: &str) -> (u16, String) {
    (400, json!({"error": error}).to_string())
}

fn answer(
    issuer: &str,
    behaviour: &Mutex<Behaviour>,
    store: &Mutex<Store>,
    request: &Request,
) -> (u16, String) {
    let b = behaviour.lock().unwrap();
    let mut s = store.lock().unwrap();
    s.seen.push(request.path.clone());
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/.well-known/openid-configuration") => {
            let methods = if b.no_s256 {
                json!(["plain"])
            } else {
                json!(["S256"])
            };
            (
                200,
                json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "userinfo_endpoint": format!("{issuer}/userinfo"),
                    "jwks_uri": format!("{issuer}/jwks"),
                    "response_types_supported": ["code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["RS256", "PS256", "ES256", "EdDSA"],
                    "code_challenge_methods_supported": methods,
                    "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post", "none"],
                    "scopes_supported": ["openid", "profile", "email", "groups", "offline_access"],
                })
                .to_string(),
            )
        }
        ("GET", "/jwks") => {
            let keys: Vec<Value> = if b.hide_key {
                vec![]
            } else {
                vec![b.key.jwk()]
            };
            (200, json!({"keys": keys}).to_string())
        }
        ("POST", "/token") => {
            let fields = form(&request.body);
            s.token_requests.push(fields.clone());
            if let Some(status) = b.token_status {
                return (status, "{}".into());
            }
            if let Some(wanted) = &b.client_secret {
                let basic = request
                    .headers
                    .get("authorization")
                    .and_then(|v| v.strip_prefix("Basic "))
                    .and_then(|v| {
                        use base64::Engine;
                        base64::engine::general_purpose::STANDARD.decode(v).ok()
                    })
                    .map(|v| String::from_utf8_lossy(&v).into_owned());
                let sent = basic
                    .and_then(|v| v.split_once(':').map(|(_, s)| s.to_owned()))
                    .map(|s| {
                        url::form_urlencoded::parse(format!("x={s}").as_bytes())
                            .next()
                            .map(|(_, v)| v.into_owned())
                            .unwrap_or_default()
                    })
                    .or_else(|| fields.get("client_secret").cloned());
                if sent.as_deref() != Some(wanted.as_str()) {
                    return (401, json!({"error": "invalid_client"}).to_string());
                }
            }
            s.counter += 1;
            let n = s.counter;
            let (nonce, give_id_token) = match fields.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    let Some(grant) = fields.get("code").and_then(|c| s.codes.remove(c)) else {
                        return oauth_error("invalid_grant");
                    };
                    let verifier = fields.get("code_verifier").cloned().unwrap_or_default();
                    if grant.method != "S256"
                        || challenge_of(&verifier) != grant.challenge
                        || fields.get("redirect_uri") != Some(&grant.redirect_uri)
                    {
                        return oauth_error("invalid_grant");
                    }
                    (Some(grant.nonce), true)
                }
                Some("refresh_token") => {
                    if let Some(error) = &b.refresh_error {
                        return oauth_error(error);
                    }
                    let known = fields
                        .get("refresh_token")
                        .is_some_and(|t| s.refresh.contains_key(t));
                    if !known {
                        return oauth_error("invalid_grant");
                    }
                    (None, b.refresh_id_token)
                }
                _ => return oauth_error("unsupported_grant_type"),
            };
            let access = format!("access-{n}");
            s.access.insert(access.clone(), b.subject.clone());
            let mut reply = json!({
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": b.access_expires_in,
            });
            if b.give_refresh_token {
                let refresh = format!("refresh-{n}");
                s.refresh.insert(refresh.clone(), b.subject.clone());
                reply["refresh_token"] = json!(refresh);
            }
            if give_id_token {
                reply["id_token"] = json!(id_token(issuer, &b, nonce.as_deref()));
            }
            (200, reply.to_string())
        }
        ("GET", "/userinfo") => {
            if let Some(status) = b.userinfo_status {
                return (status, "{}".into());
            }
            let token = request
                .headers
                .get("authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .unwrap_or_default();
            let Some(subject) = s.access.get(token) else {
                return (401, "{}".into());
            };
            let mut info = Map::new();
            let sub = if b.userinfo_other_subject {
                "someone-else".to_owned()
            } else {
                subject.clone()
            };
            info.insert("sub".into(), json!(sub));
            for (key, value) in &b.userinfo {
                info.insert(key.clone(), value.clone());
            }
            (200, Value::Object(info).to_string())
        }
        _ => (404, "{}".into()),
    }
}
