//! Talking to the provider: its discovery document and keys, the token
//! endpoint (authorization code with PKCE, refresh), and UserInfo.
//!
//! Every request goes over `https://` with the configured certificate trust
//! (public authorities, a CA file, or a pinned fingerprint: the directory's
//! rules, [`crate::accounts::directory::tls`]); redirects are not followed,
//! so nothing is ever sent to an address the provider did not publish.
//! Answers are size-limited. Discovery documents and key sets are kept for
//! an hour; an ID token signed with a key not in the kept set makes the set
//! be read again (at most every [`MIN_JWKS_REFRESH`]), so a provider's key
//! rotation needs nothing from the admin.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use super::jwt::{self, Expect, Jwks, VerifyError};
use super::{https_url, issuer_base, OidcConfig, OidcError, Tokens};

/// Longest answer read from the provider.
pub const MAX_BODY: usize = 512 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a discovery document and key set are kept.
pub const CACHE_FOR: Duration = Duration::from_secs(60 * 60);
/// The key set is read again for an unknown key at most this often.
pub const MIN_JWKS_REFRESH: Duration = Duration::from_secs(30);
const WHOSE: &str = "The sign-in provider's";

/// The parts of a provider's discovery document this recorder uses.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub userinfo_endpoint: Option<String>,
    pub jwks_uri: String,
    #[serde(default)]
    pub response_types_supported: Vec<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    pub id_token_signing_alg_values_supported: Option<Vec<String>>,
    #[serde(default)]
    pub scopes_supported: Option<Vec<String>>,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

impl Discovery {
    /// Why this document cannot be used for `config`, or `Ok`.
    pub fn check(&self, config: &OidcConfig) -> Result<(), String> {
        if issuer_base(&self.issuer) != issuer_base(&config.issuer) {
            return Err(format!(
                "the provider says its issuer is '{}', not the address entered",
                self.issuer.chars().take(200).collect::<String>()
            ));
        }
        for (url, what) in [
            (&self.authorization_endpoint, "Its authorization endpoint"),
            (&self.token_endpoint, "Its token endpoint"),
            (&self.jwks_uri, "Its key set address"),
        ] {
            https_url(url, what)?;
        }
        if let Some(url) = &self.userinfo_endpoint {
            https_url(url, "Its UserInfo endpoint")?;
        }
        if !self.response_types_supported.is_empty()
            && !self.response_types_supported.iter().any(|t| t == "code")
        {
            return Err("the provider does not offer the authorization code flow".into());
        }
        if let Some(methods) = &self.code_challenge_methods_supported {
            if !methods.iter().any(|m| m == "S256") {
                return Err("the provider does not offer PKCE with S256".into());
            }
        }
        Ok(())
    }

    /// Whether the client secret goes in an HTTP Basic header (the default)
    /// rather than the form.
    fn basic_auth(&self) -> bool {
        match &self.token_endpoint_auth_methods_supported {
            Some(methods) => {
                methods.iter().any(|m| m == "client_secret_basic")
                    || !methods.iter().any(|m| m == "client_secret_post")
            }
            None => true,
        }
    }
}

/// What the token endpoint gave. Printed without the tokens.
pub struct TokenSet {
    pub access_token: Zeroizing<String>,
    pub refresh_token: Option<Zeroizing<String>>,
    pub id_token: Option<String>,
    pub expires_in: Option<u64>,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("refresh_token", &self.refresh_token.is_some())
            .field("id_token", &self.id_token.is_some())
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

impl TokenSet {
    /// What re-checks keep, `previous` giving the refresh token when the
    /// provider did not send a new one.
    pub fn tokens(&self, now: Instant, previous: Option<&Tokens>) -> Tokens {
        Tokens {
            access_token: self.access_token.clone(),
            refresh_token: self
                .refresh_token
                .clone()
                .or_else(|| previous.and_then(|p| p.refresh_token.clone())),
            access_expires: self
                .expires_in
                .map(|secs| now + Duration::from_secs(secs.min(365 * 24 * 3600))),
        }
    }
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    expires_in: Option<Value>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

/// Seconds since 1970.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// An error code or description from the provider, safe to log and show.
fn plain(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// A failed request in words an admin can act on.
/// The TLS error in `error`, if any: I/O errors wrap it, sometimes twice,
/// and an I/O error's `source` skips the error it wraps.
fn rustls_error_in<'a>(
    error: &'a (dyn std::error::Error + 'static),
    depth: usize,
) -> Option<&'a rustls::Error> {
    if let Some(problem) = error.downcast_ref::<rustls::Error>() {
        return Some(problem);
    }
    let inner: &(dyn std::error::Error + 'static) =
        error.downcast_ref::<std::io::Error>()?.get_ref()?;
    if depth == 0 {
        return None;
    }
    rustls_error_in(inner, depth - 1)
}

fn http_error(error: &reqwest::Error) -> OidcError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(problem) = rustls_error_in(current, 4) {
            return OidcError::Tls(
                crate::accounts::directory::tls::certificate_problem(problem, WHOSE)
                    .unwrap_or_else(|| {
                        format!("The secure connection to the sign-in provider failed: {problem}")
                    }),
            );
        }
        source = current.source();
    }
    if error.is_timeout() {
        OidcError::Unreachable("it did not answer in time".into())
    } else if error.is_connect() {
        OidcError::Unreachable(
            "could not connect (check the address and this computer's network)".into(),
        )
    } else {
        OidcError::Unreachable("the request failed".into())
    }
}

/// An answer's body, up to [`MAX_BODY`].
async fn body(mut response: reqwest::Response) -> Result<Vec<u8>, OidcError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY as u64)
    {
        return Err(OidcError::Provider("its answer is too large".into()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| http_error(&e))? {
        if bytes.len() + chunk.len() > MAX_BODY {
            return Err(OidcError::Provider("its answer is too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The provider's OAuth error in an answer that is not a success.
fn oauth_error(status: reqwest::StatusCode, bytes: &[u8]) -> OidcError {
    let answer: Map<String, Value> = serde_json::from_slice(bytes).unwrap_or_default();
    let code = answer
        .get("error")
        .and_then(Value::as_str)
        .map(|c| plain(c, 64))
        .unwrap_or_default();
    let description = answer
        .get("error_description")
        .and_then(Value::as_str)
        .map(|d| plain(d, 160))
        .filter(|d| !d.is_empty());
    let detail = match &description {
        Some(text) => format!("{code}: {text}"),
        None if code.is_empty() => format!("HTTP {}", status.as_u16()),
        None => code.clone(),
    };
    match code.as_str() {
        "invalid_grant" => OidcError::Revoked(detail),
        "invalid_client" | "unauthorized_client" => OidcError::ClientRefused(detail),
        _ => OidcError::Provider(detail),
    }
}

#[derive(Default)]
struct Cache {
    /// The trust settings it was made for, and the client.
    http: Option<((String, String), reqwest::Client)>,
    /// The issuer and trust settings it was read with.
    discovery: Option<(String, (String, String), Discovery, Instant)>,
    jwks: Option<(String, Jwks, Instant)>,
    jwks_read: Option<Instant>,
}

/// The provider's client, with what it keeps between sign-ins.
#[derive(Default)]
pub struct OidcClient {
    cache: Mutex<Cache>,
}

fn locked(mutex: &Mutex<Cache>) -> std::sync::MutexGuard<'_, Cache> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

fn trust_of(config: &OidcConfig) -> (String, String) {
    (
        config.ca_file.trim().to_owned(),
        config.fingerprint.trim().to_owned(),
    )
}

impl OidcClient {
    /// Forget what was kept (the settings changed).
    pub fn forget(&self) {
        *locked(&self.cache) = Cache::default();
    }

    /// The HTTP client for `config`'s certificate trust.
    async fn http(&self, config: &OidcConfig) -> Result<reqwest::Client, OidcError> {
        let trust = trust_of(config);
        if let Some((kept, client)) = &locked(&self.cache).http {
            if *kept == trust {
                return Ok(client.clone());
            }
        }
        let (ca_file, fingerprint) = trust.clone();
        // Reads the CA file: off the async workers.
        let tls = tokio::task::spawn_blocking(move || {
            crate::accounts::directory::tls::client_config_of(&ca_file, &fingerprint)
        })
        .await
        .map_err(|_| OidcError::Settings("TLS could not be set up".into()))?
        .map_err(OidcError::Settings)?;
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("NeuroWatch/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| OidcError::Settings("The HTTPS client could not be set up".into()))?;
        locked(&self.cache).http = Some((trust, client.clone()));
        Ok(client)
    }

    async fn get(
        &self,
        config: &OidcConfig,
        url: &str,
        bearer: Option<&str>,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), OidcError> {
        let http = self.http(config).await?;
        let mut request = http.get(url).header("Accept", "application/json");
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|e| http_error(&e))?;
        let status = response.status();
        Ok((status, body(response).await?))
    }

    /// The provider's discovery document, read again when `fresh`.
    pub async fn discover(&self, config: &OidcConfig, fresh: bool) -> Result<Discovery, OidcError> {
        let issuer = issuer_base(&config.issuer).to_owned();
        let trust = trust_of(config);
        if !fresh {
            if let Some((kept_issuer, kept_trust, doc, at)) = &locked(&self.cache).discovery {
                if *kept_issuer == issuer && *kept_trust == trust && at.elapsed() < CACHE_FOR {
                    return Ok(doc.clone());
                }
            }
        }
        https_url(&issuer, "The issuer address").map_err(OidcError::Settings)?;
        let url = format!("{issuer}/.well-known/openid-configuration");
        let (status, bytes) = self.get(config, &url, None).await?;
        if !status.is_success() {
            return Err(OidcError::Provider(format!(
                "its discovery document answered HTTP {} (check the issuer address)",
                status.as_u16()
            )));
        }
        let doc: Discovery = serde_json::from_slice(&bytes).map_err(|_| {
            OidcError::Provider("its discovery document is not an OpenID Connect one".into())
        })?;
        doc.check(config).map_err(OidcError::Provider)?;
        let mut cache = locked(&self.cache);
        if cache
            .discovery
            .as_ref()
            .is_some_and(|(_, _, kept, _)| kept.jwks_uri != doc.jwks_uri)
        {
            cache.jwks = None;
        }
        cache.discovery = Some((issuer, trust, doc.clone(), Instant::now()));
        Ok(doc)
    }

    /// The provider's signing keys, read again when `fresh`.
    pub async fn jwks(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        fresh: bool,
    ) -> Result<Jwks, OidcError> {
        if !fresh {
            if let Some((uri, keys, at)) = &locked(&self.cache).jwks {
                if *uri == discovery.jwks_uri && at.elapsed() < CACHE_FOR {
                    return Ok(keys.clone());
                }
            }
        }
        locked(&self.cache).jwks_read = Some(Instant::now());
        let (status, bytes) = self.get(config, &discovery.jwks_uri, None).await?;
        if !status.is_success() {
            return Err(OidcError::Provider(format!(
                "its key set answered HTTP {}",
                status.as_u16()
            )));
        }
        let keys = jwt::parse_jwks(&bytes).map_err(OidcError::Provider)?;
        if keys.keys.is_empty() {
            return Err(OidcError::Provider(
                "its key set has no signing key this recorder can use".into(),
            ));
        }
        locked(&self.cache).jwks = Some((discovery.jwks_uri.clone(), keys.clone(), Instant::now()));
        Ok(keys)
    }

    /// The claims of `id_token` once its signature and claims are checked.
    pub async fn verify_id_token(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        id_token: &str,
        nonce: Option<&str>,
        subject: Option<&str>,
    ) -> Result<Map<String, Value>, OidcError> {
        let jws = jwt::decode(id_token).map_err(OidcError::InvalidToken)?;
        if let Some(algs) = &discovery.id_token_signing_alg_values_supported {
            if !algs.iter().any(|a| a == jws.alg.name()) {
                return Err(OidcError::InvalidToken(format!(
                    "it is signed with {}, which the provider does not list",
                    jws.alg.name()
                )));
            }
        }
        let keys = self.jwks(config, discovery, false).await?;
        match jwt::verify(&jws, &keys) {
            Ok(()) => {}
            Err(VerifyError::BadSignature) => {
                return Err(OidcError::InvalidToken("its signature is wrong".into()))
            }
            Err(VerifyError::NoKey) => {
                let may = locked(&self.cache)
                    .jwks_read
                    .is_none_or(|at| at.elapsed() >= MIN_JWKS_REFRESH);
                if !may {
                    return Err(OidcError::InvalidToken(
                        "it is signed with a key the provider does not publish".into(),
                    ));
                }
                let keys = self.jwks(config, discovery, true).await?;
                jwt::verify(&jws, &keys).map_err(|_| {
                    OidcError::InvalidToken(
                        "it is signed with a key the provider does not publish".into(),
                    )
                })?;
            }
        }
        jwt::check_claims(
            &jws.claims,
            &Expect {
                issuer: &discovery.issuer,
                client_id: config.client_id.trim(),
                nonce,
                subject,
                now: unix_now(),
            },
        )
        .map_err(OidcError::InvalidToken)?;
        Ok(jws.claims)
    }

    async fn token_request(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        secret: Option<&str>,
        fields: &[(&str, &str)],
    ) -> Result<TokenSet, OidcError> {
        let http = self.http(config).await?;
        let client_id = config.client_id.trim();
        let basic = secret.filter(|_| discovery.basic_auth());
        // The serializer is not `Send`: it is gone before the request is.
        let form = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in fields {
                form.append_pair(key, value);
            }
            match (secret, basic) {
                (Some(secret), None) => {
                    form.append_pair("client_id", client_id);
                    form.append_pair("client_secret", secret);
                }
                (_, Some(_)) => {}
                (None, None) => {
                    form.append_pair("client_id", client_id);
                }
            }
            Zeroizing::new(form.finish())
        };
        let mut request = http
            .post(&discovery.token_endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .body(form.as_bytes().to_vec());
        if let Some(secret) = basic {
            // RFC 6749 §2.3.1: both form-encoded before Basic.
            let encode = |text: &str| {
                url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>()
            };
            let secret = Zeroizing::new(encode(secret));
            request = request.basic_auth(encode(client_id), Some(secret.as_str()));
        }
        let response = request.send().await.map_err(|e| http_error(&e))?;
        let status = response.status();
        let bytes = Zeroizing::new(body(response).await?);
        if status.is_server_error() {
            return Err(OidcError::Provider(format!(
                "its token endpoint answered HTTP {}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(oauth_error(status, &bytes));
        }
        let answer: TokenAnswer = serde_json::from_slice(&bytes).map_err(|_| {
            OidcError::Provider("its token endpoint answered something unexpected".into())
        })?;
        if !answer.token_type.eq_ignore_ascii_case("bearer") {
            return Err(OidcError::Provider(format!(
                "it gave a '{}' token, not a bearer token",
                plain(&answer.token_type, 32)
            )));
        }
        if answer.access_token.is_empty() || answer.access_token.len() > jwt::MAX_TOKEN {
            return Err(OidcError::Provider("it gave no usable access token".into()));
        }
        let expires_in = match &answer.expires_in {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(text)) => text.trim().parse().ok(),
            _ => None,
        };
        Ok(TokenSet {
            access_token: Zeroizing::new(answer.access_token),
            refresh_token: answer
                .refresh_token
                .filter(|t| !t.is_empty() && t.len() <= jwt::MAX_TOKEN)
                .map(Zeroizing::new),
            id_token: answer.id_token.filter(|t| !t.is_empty()),
            expires_in,
        })
    }

    /// The tokens for an authorization code, proved with the PKCE
    /// `verifier`.
    pub async fn exchange_code(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        secret: Option<&str>,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<TokenSet, OidcError> {
        self.token_request(
            config,
            discovery,
            secret,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
            ],
        )
        .await
    }

    /// New tokens for a refresh token (re-checks).
    pub async fn refresh(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        secret: Option<&str>,
        refresh_token: &str,
    ) -> Result<TokenSet, OidcError> {
        self.token_request(
            config,
            discovery,
            secret,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
        )
        .await
    }

    /// The UserInfo endpoint's claims for an access token. `None` when the
    /// provider has no UserInfo endpoint.
    pub async fn userinfo(
        &self,
        config: &OidcConfig,
        discovery: &Discovery,
        access_token: &str,
    ) -> Result<Option<Map<String, Value>>, OidcError> {
        let Some(url) = &discovery.userinfo_endpoint else {
            return Ok(None);
        };
        let (status, bytes) = self.get(config, url, Some(access_token)).await?;
        if matches!(status.as_u16(), 401 | 403) {
            return Err(OidcError::Revoked(
                "UserInfo no longer accepts the access token".into(),
            ));
        }
        if !status.is_success() {
            return Err(OidcError::Provider(format!(
                "its UserInfo endpoint answered HTTP {}",
                status.as_u16()
            )));
        }
        serde_json::from_slice::<Map<String, Value>>(&bytes)
            .map(Some)
            .map_err(|_| {
                OidcError::Provider(
                    "its UserInfo answer is not JSON (signed UserInfo is not supported)".into(),
                )
            })
    }

    /// The authorization request the browser opens.
    pub fn authorize_url(
        config: &OidcConfig,
        discovery: &Discovery,
        state: &str,
        nonce: &str,
        challenge: &str,
        redirect_uri: &str,
    ) -> Result<String, OidcError> {
        let mut url = https_url(
            &discovery.authorization_endpoint,
            "Its authorization endpoint",
        )
        .map_err(OidcError::Provider)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", config.client_id.trim())
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", &config.scope_param())
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }
}
