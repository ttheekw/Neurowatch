//! Single sign-on: OpenID Connect accounts on this recorder.
//!
//! Off by default (`accounts.oidc.enabled`), and used only while local
//! sign-in is required (`accounts.enabled`). With it on, the sign-in card
//! offers "Sign in with <provider>": the desktop app opens the provider's
//! sign-in page in the system browser, and the provider sends the browser
//! back to this recorder on a loopback address that listens only while that
//! sign-in waits ([`loopback`], RFC 8252).
//!
//! - **The protocol.** Authorization Code with PKCE (`S256`), a random
//!   `state` and `nonce` per sign-in ([`flow`]). The provider is found by its
//!   discovery document (`<issuer>/.well-known/openid-configuration`); the
//!   ID token's signature is checked with the provider's published keys
//!   ([`jwt`]), and its issuer, audience, expiry, issue time and nonce are
//!   checked before anything else is read from it. Only `https://` issuers
//!   and endpoints are used ([`provider`]); their certificates are checked
//!   like the directory's (public authorities, a CA file, or a pinned
//!   SHA-256 fingerprint).
//! - **Who may sign in, as what.** The same ordered group → role mappings as
//!   directory sign-in ([`GroupMapping`]): of the groups the provider names
//!   (the configured claim, default `groups`, from the ID token or else from
//!   the UserInfo endpoint), the highest mapped role wins; no mapped group,
//!   no sign-in.
//! - **Created on first sign-in.** A user gets a record in
//!   `accounts.oidc_users` ([`OidcUser`]) bound to the provider's issuer and
//!   their subject (`sub`), named `oidc:<their name>` everywhere on this
//!   recorder. A local name cannot contain `:`, so these never match or
//!   shadow a local or directory account. Role and cameras are read again
//!   at every sign-in and every re-check ([`recheck`]).
//! - **Two-step sign-in.** With "Trust the provider's MFA" on (the default),
//!   a user whose ID token says the provider checked a second factor (its
//!   `amr` claim, [`amr_shows_mfa`]) is not asked for NeuroWatch's own code.
//!   Otherwise a user who turned on NeuroWatch's two-step sign-in gives a
//!   code after the provider's sign-in, as a local user does.
//! - **Secrets.** The client secret (confidential clients only) is sealed
//!   under its own key file ([`secret`]) and never returned. Access and
//!   refresh tokens live only in memory, in the session store, and are
//!   never written to disk, logs or the audit log.
//!
//! At least one local admin account must exist while single sign-on is on,
//! so an admin can always sign in when the provider cannot be reached.

pub mod flow;
pub mod jwt;
pub mod loopback;
#[cfg(test)]
pub mod mock;
pub mod provider;
pub mod recheck;
pub mod secret;

use std::fmt;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

use super::directory::{self, Grant, GroupMapping};
use super::two_step::{SealedSecret, TwoStep};
use super::Role;

/// What a single sign-on user's name starts with on this recorder.
pub const PREFIX: &str = "oidc:";
/// What the sign-in card calls the provider when it has no name.
pub const DEFAULT_LABEL: &str = "Single sign-on";
pub const DEFAULT_SCOPES: [&str; 4] = ["openid", "profile", "email", "groups"];
pub const DEFAULT_GROUPS_CLAIM: &str = "groups";
pub const DEFAULT_USERNAME_CLAIM: &str = "preferred_username";
/// The redirect address to register with the provider. The port is chosen
/// at each sign-in; providers that follow RFC 8252 accept any port on a
/// loopback redirect.
pub const REDIRECT_URI_HINT: &str = "http://127.0.0.1/callback";
/// Users with a record on this recorder.
pub const MAX_OIDC_USERS: usize = 1000;
pub const MAX_SCOPES: usize = 20;
/// Longest name taken from a claim, in characters.
pub const MAX_NAME: usize = 256;
const MAX_TEXT: usize = 1024;
/// Most groups read from one user's claims.
pub const MAX_GROUPS: usize = 1000;

/// `amr` values (RFC 8176, and ones providers use beside it) that say the
/// provider checked more than a password.
pub const MFA_AMR: &[&str] = &[
    "mfa", "otp", "hwk", "swk", "fido", "sms", "totp", "webauthn",
];

/// The `accounts.oidc` section of the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OidcConfig {
    pub enabled: bool,
    /// What the sign-in card calls the provider ("Sign in with Contoso");
    /// empty: [`DEFAULT_LABEL`].
    pub label: String,
    /// `https://…`: the provider's issuer identifier.
    pub issuer: String,
    pub client_id: String,
    /// A confidential client's secret, sealed ([`secret`]); none for a
    /// public client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SealedSecret>,
    pub scopes: Vec<String>,
    /// The claim listing the user's groups (a name, or a dotted path such as
    /// `realm_access.roles`).
    pub groups_claim: String,
    /// Ask the UserInfo endpoint for the groups when the ID token has none.
    pub userinfo_groups: bool,
    /// The claim naming the user on this recorder (then `email`, then `sub`).
    pub username_claim: String,
    /// A PEM file of the certificate authorities trusted instead of the
    /// public ones.
    pub ca_file: String,
    /// The SHA-256 of the only server certificate accepted.
    pub fingerprint: String,
    pub mappings: Vec<GroupMapping>,
    /// Skip NeuroWatch's own two-step sign-in when the ID token's `amr` says
    /// the provider checked a second factor.
    pub trust_provider_mfa: bool,
    pub recheck_interval_secs: u64,
}

impl Default for OidcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            label: String::new(),
            issuer: String::new(),
            client_id: String::new(),
            client_secret: None,
            scopes: DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            groups_claim: DEFAULT_GROUPS_CLAIM.into(),
            userinfo_groups: true,
            username_claim: DEFAULT_USERNAME_CLAIM.into(),
            ca_file: String::new(),
            fingerprint: String::new(),
            mappings: Vec::new(),
            trust_provider_mfa: true,
            recheck_interval_secs: directory::DEFAULT_RECHECK_SECS,
        }
    }
}

fn plain_text(value: &str, what: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(format!("{what} is too long or has control characters"));
    }
    Ok(())
}

/// A scope token (RFC 6749 §3.3): printable ASCII without space, `"` or `\`.
fn valid_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope.len() <= 128
        && scope
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
}

/// A claim name or dotted path: not empty, no spaces or control characters.
pub fn valid_claim_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 128
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// `url` as an `https://` address of the provider, or why it cannot be one.
/// `what` names it in the message.
pub fn https_url(url: &str, what: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(url.trim())
        .map_err(|_| format!("{what} is not a valid https:// address"))?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "{what} must start with https:// (single sign-on never uses unencrypted addresses)"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{what} must not hold a user name or password"));
    }
    if parsed.fragment().is_some() {
        return Err(format!("{what} must not have a #fragment"));
    }
    match parsed.host() {
        Some(url::Host::Domain(name)) if !name.is_empty() => {}
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => {}
        _ => return Err(format!("{what} has no server name")),
    }
    Ok(parsed)
}

/// The issuer as configured, without a trailing `/` (discovery documents
/// differ on it; the ID token's `iss` is compared with the document's own).
pub fn issuer_base(issuer: &str) -> &str {
    issuer.trim().trim_end_matches('/')
}

impl OidcConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The provider's name at sign-in.
    pub fn display_label(&self) -> &str {
        let label = self.label.trim();
        if label.is_empty() {
            DEFAULT_LABEL
        } else {
            label
        }
    }

    pub fn recheck_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.recheck_interval_secs
                .clamp(directory::MIN_RECHECK_SECS, directory::MAX_RECHECK_SECS),
        )
    }

    /// The `scope` parameter: the scopes in order, `openid` first.
    pub fn scope_param(&self) -> String {
        let mut scopes: Vec<&str> = vec!["openid"];
        for scope in &self.scopes {
            if !scopes.contains(&scope.as_str()) {
                scopes.push(scope);
            }
        }
        scopes.join(" ")
    }

    /// Why these settings cannot be saved, or `Ok`. Every field is checked
    /// for its form; turned on, everything sign-in needs must be there.
    pub fn validate(&self) -> Result<(), String> {
        plain_text(&self.label, "The name shown at sign-in", 64)?;
        plain_text(&self.issuer, "The issuer address", MAX_TEXT)?;
        plain_text(&self.client_id, "The client ID", 256)?;
        plain_text(&self.ca_file, "The CA certificate file", MAX_TEXT)?;
        directory::tls::check_trust_of(&self.ca_file, &self.fingerprint)?;
        if !self.issuer.trim().is_empty() {
            let url = https_url(&self.issuer, "The issuer address")?;
            if url.query().is_some() {
                return Err("The issuer address must not have a ?query".into());
            }
        }
        if self.scopes.len() > MAX_SCOPES {
            return Err(format!("At most {MAX_SCOPES} scopes"));
        }
        if let Some(bad) = self.scopes.iter().find(|s| !valid_scope(s)) {
            return Err(format!("'{bad}' is not a scope"));
        }
        for (claim, what) in [
            (&self.groups_claim, "groups claim"),
            (&self.username_claim, "user name claim"),
        ] {
            if !valid_claim_name(claim) {
                return Err(format!("Enter the {what}'s name (no spaces)"));
            }
        }
        if !(directory::MIN_RECHECK_SECS..=directory::MAX_RECHECK_SECS)
            .contains(&self.recheck_interval_secs)
        {
            return Err(format!(
                "Re-check signed-in users every {} minute to {} hours",
                directory::MIN_RECHECK_SECS / 60,
                directory::MAX_RECHECK_SECS / 3600
            ));
        }
        if self.mappings.len() > directory::MAX_MAPPINGS {
            return Err(format!(
                "At most {} group mappings",
                directory::MAX_MAPPINGS
            ));
        }
        for mapping in &self.mappings {
            if mapping.group.trim().is_empty() {
                return Err("Every group mapping needs a group".into());
            }
            plain_text(&mapping.group, "A group name", MAX_TEXT)?;
            if mapping.cameras.len() > 1000 {
                return Err("A group mapping lists too many cameras".into());
            }
        }
        if !self.enabled {
            return Ok(());
        }
        if self.issuer.trim().is_empty() {
            return Err("Enter the provider's issuer address (https://…)".into());
        }
        if self.client_id.trim().is_empty() {
            return Err("Enter the client ID the provider gave this app".into());
        }
        if self.mappings.is_empty() {
            return Err(
                "Map at least one provider group to a role, or nobody could sign in".into(),
            );
        }
        Ok(())
    }

    /// Whether `other` would send the stored client secret somewhere else
    /// (another provider or client): it must then be entered again.
    pub fn secret_goes_elsewhere(&self, other: &Self) -> bool {
        let issuer = |c: &Self| issuer_base(&c.issuer).to_lowercase();
        issuer(self) != issuer(other) || self.client_id.trim() != other.client_id.trim()
    }

    /// The settings as an admin sees them: never the client secret, only
    /// whether one is stored.
    pub fn view(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "label": self.label,
            "issuer": self.issuer,
            "client_id": self.client_id,
            "has_client_secret": self.client_secret.is_some(),
            "scopes": self.scopes,
            "groups_claim": self.groups_claim,
            "userinfo_groups": self.userinfo_groups,
            "username_claim": self.username_claim,
            "ca_file": self.ca_file,
            "fingerprint": self.fingerprint,
            "mappings": self.mappings,
            "trust_provider_mfa": self.trust_provider_mfa,
            "recheck_interval_secs": self.recheck_interval_secs,
            "redirect_uri": REDIRECT_URI_HINT,
        })
    }

    /// `self` with the fields `changes` (an `accounts.oidc.set` or
    /// `accounts.oidc.test` request) sets. The client secret is not one of
    /// them (see the handler).
    pub fn with_changes(&self, changes: &Value) -> Result<Self, String> {
        let mut next = self.clone();
        let text = |key: &str, into: &mut String| -> Result<(), String> {
            match changes.get(key) {
                None | Some(Value::Null) => Ok(()),
                Some(Value::String(value)) => {
                    *into = value.trim().to_owned();
                    Ok(())
                }
                Some(_) => Err(format!("'{key}' must be text")),
            }
        };
        let flag = |key: &str, into: &mut bool| -> Result<(), String> {
            match changes.get(key) {
                None | Some(Value::Null) => Ok(()),
                Some(Value::Bool(value)) => {
                    *into = *value;
                    Ok(())
                }
                Some(_) => Err(format!("'{key}' must be true or false")),
            }
        };
        flag("enabled", &mut next.enabled)?;
        text("label", &mut next.label)?;
        text("issuer", &mut next.issuer)?;
        text("client_id", &mut next.client_id)?;
        text("groups_claim", &mut next.groups_claim)?;
        flag("userinfo_groups", &mut next.userinfo_groups)?;
        text("username_claim", &mut next.username_claim)?;
        text("ca_file", &mut next.ca_file)?;
        text("fingerprint", &mut next.fingerprint)?;
        flag("trust_provider_mfa", &mut next.trust_provider_mfa)?;
        if let Some(value) = changes.get("scopes").filter(|v| !v.is_null()) {
            // A list, or one space-separated text.
            let list: Vec<String> = match value {
                Value::String(text) => text.split_whitespace().map(str::to_owned).collect(),
                _ => serde_json::from_value(value.clone())
                    .map_err(|_| "'scopes' must be a list of scopes")?,
            };
            let mut scopes: Vec<String> = Vec::new();
            for scope in list.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if !scopes.iter().any(|s| s == scope) {
                    scopes.push(scope.to_owned());
                }
            }
            if !scopes.iter().any(|s| s == "openid") {
                scopes.insert(0, "openid".into());
            }
            next.scopes = scopes;
        }
        if let Some(value) = changes.get("mappings").filter(|v| !v.is_null()) {
            let mappings: Vec<GroupMapping> = serde_json::from_value(value.clone()).map_err(|_| {
                "'mappings' must be a list of {group, role, cameras} (role: viewer, operator or admin)"
            })?;
            next.mappings = mappings
                .into_iter()
                .map(|m| GroupMapping {
                    group: m.group.trim().to_owned(),
                    cameras: if m.role == Role::Admin {
                        Vec::new()
                    } else {
                        m.cameras
                    },
                    role: m.role,
                })
                .collect();
        }
        if let Some(value) = changes
            .get("recheck_interval_secs")
            .filter(|v| !v.is_null())
        {
            next.recheck_interval_secs = value
                .as_u64()
                .ok_or("'recheck_interval_secs' must be a whole number of seconds")?;
        }
        if next.groups_claim.is_empty() {
            next.groups_claim = DEFAULT_GROUPS_CLAIM.into();
        }
        if next.username_claim.is_empty() {
            next.username_claim = DEFAULT_USERNAME_CLAIM.into();
        }
        Ok(next)
    }
}

/// A single sign-on user as this recorder keeps them (created at their
/// first sign-in). Never a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcUser {
    /// `oidc:<name>`, in lower case.
    pub username: String,
    /// The provider's issuer when they signed in.
    pub issuer: String,
    /// Their subject (`sub`) at that issuer: who they are, whatever their
    /// name.
    pub subject: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
    pub role: Role,
    #[serde(default)]
    pub cameras: Vec<String>,
    /// NeuroWatch's own two-step sign-in, when they turned it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_step: Option<TwoStep>,
}

impl OidcUser {
    pub fn view(&self) -> Value {
        json!({
            "username": self.username,
            "display_name": self.display_name,
            "email": self.email,
            "role": self.role,
            "cameras": if self.role == Role::Admin { Vec::new() } else { self.cameras.clone() },
            "two_step": self.two_step.is_some(),
            "source": "oidc",
        })
    }
}

/// The name a provider's user has on this recorder.
pub fn qualified(login: &str) -> String {
    format!("{PREFIX}{}", login.trim().to_lowercase())
}

pub fn is_oidc_name(name: &str) -> bool {
    name.get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
}

/// A claim of `claims` by name, or else by a dotted path
/// (`realm_access.roles`). Names with dots (`https://example.com/groups`)
/// are found as they are first.
pub fn claim<'a>(claims: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    if let Some(value) = claims.get(name) {
        return Some(value);
    }
    if !name.contains('.') {
        return None;
    }
    let mut parts = name.split('.');
    let mut value = claims.get(parts.next()?)?;
    for part in parts {
        value = value.as_object()?.get(part)?;
    }
    Some(value)
}

/// The groups a claim's value names: a list of texts, or one text of names
/// separated by commas or spaces.
pub fn groups_of(value: &Value) -> Vec<String> {
    let mut groups: Vec<String> = match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Value::String(text) => text
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    groups.retain(|g| !g.is_empty() && g.chars().count() <= MAX_TEXT);
    groups.truncate(MAX_GROUPS);
    groups
}

/// What `mappings` give a member of `groups`: as directory sign-in
/// ([`directory::resolve`]), with groups compared whole (case does not
/// matter): a group's name, ID or path exactly as the provider sends it.
pub fn resolve(mappings: &[GroupMapping], groups: &[String]) -> Option<Grant> {
    let matching: Vec<&GroupMapping> = mappings
        .iter()
        .filter(|m| {
            let wanted = m.group.trim().to_lowercase();
            groups.iter().any(|g| g.trim().to_lowercase() == wanted)
        })
        .collect();
    directory::grant_of(&matching)
}

/// Whether an ID token's `amr` says the provider checked a second factor.
pub fn amr_shows_mfa(amr: &[String]) -> bool {
    amr.iter()
        .any(|method| MFA_AMR.contains(&method.to_ascii_lowercase().as_str()))
}

/// The `amr` claim's values.
pub fn amr_of(claims: &Map<String, Value>) -> Vec<String> {
    match claims.get("amr") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .take(32)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(one)) => vec![one.clone()],
        _ => Vec::new(),
    }
}

/// Who signed in, from their ID token's claims (and UserInfo's, if read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub subject: String,
    /// `oidc:<name>`.
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub groups: Vec<String>,
    pub amr: Vec<String>,
}

fn short_text(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty() && text.chars().count() <= MAX_NAME && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

/// The identity in `claims` (verified ID token claims, with UserInfo's
/// merged in where the token had none).
pub fn identity_of(config: &OidcConfig, claims: &Map<String, Value>) -> Result<Identity, String> {
    let subject = short_text(claims.get("sub")).ok_or("the ID token names no subject")?;
    let login = short_text(claim(claims, &config.username_claim))
        .or_else(|| short_text(claims.get("email")))
        .unwrap_or_else(|| subject.clone());
    let groups = claim(claims, &config.groups_claim)
        .map(groups_of)
        .unwrap_or_default();
    Ok(Identity {
        username: qualified(&login),
        display_name: short_text(claims.get("name")).unwrap_or_default(),
        email: short_text(claims.get("email")).unwrap_or_default(),
        subject,
        groups,
        amr: amr_of(claims),
    })
}

/// A signed-in user's tokens, for re-checks. In memory only: never
/// serialized, and printed as `[redacted]`.
#[derive(Clone)]
pub struct Tokens {
    pub access_token: Zeroizing<String>,
    pub refresh_token: Option<Zeroizing<String>>,
    /// When the access token stops working, if the provider said.
    pub access_expires: Option<Instant>,
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("access_expires", &self.access_expires)
            .finish()
    }
}

/// When a single sign-on user's sessions were last checked with the
/// provider, last confirmed, and the tokens to check them with.
#[derive(Debug, Clone)]
pub struct Check {
    pub checked: Instant,
    pub verified: Instant,
    pub tokens: Option<Tokens>,
    /// When this entry was made (one waiting for a two-step code is
    /// forgotten if no session follows).
    pub since: Instant,
}

/// Why the provider did not answer as hoped. Messages are for admins and
/// logs: they never hold a token, code or secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OidcError {
    /// The settings are incomplete or wrong (the client secret cannot be
    /// read, for one).
    Settings(String),
    /// No connection (name, network, refused, timed out).
    Unreachable(String),
    /// TLS failed (certificate refused).
    Tls(String),
    /// The provider answered something unexpected (a bad discovery
    /// document, a server error).
    Provider(String),
    /// The provider refused this app's client ID or secret.
    ClientRefused(String),
    /// The ID token failed a check (signature, issuer, audience, time,
    /// nonce).
    InvalidToken(String),
    /// The provider no longer accepts the user's grant or token (signed
    /// out, turned off, revoked).
    Revoked(String),
}

impl OidcError {
    /// Whether this says nothing about the user (the provider or the
    /// settings failed): a signed-in user is kept for a while ([`recheck`]).
    pub fn is_transient(&self) -> bool {
        !matches!(self, Self::Revoked(_))
    }

    /// A short code for the audit log.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Settings(_) => "provider_settings",
            Self::Unreachable(_) => "provider_unreachable",
            Self::Tls(_) => "provider_tls",
            Self::Provider(_) => "provider_error",
            Self::ClientRefused(_) => "client_refused",
            Self::InvalidToken(_) => "invalid_id_token",
            Self::Revoked(_) => "token_revoked",
        }
    }
}

impl fmt::Display for OidcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(text) | Self::Tls(text) => f.write_str(text),
            Self::Unreachable(text) => write!(f, "The sign-in provider cannot be reached: {text}"),
            Self::Provider(text) => write!(f, "The sign-in provider answered unexpectedly: {text}"),
            Self::ClientRefused(text) => {
                write!(
                    f,
                    "The sign-in provider refused this app's client ID or secret: {text}"
                )
            }
            Self::InvalidToken(text) => write!(f, "The ID token was refused: {text}"),
            Self::Revoked(text) => write!(
                f,
                "The sign-in provider no longer accepts this sign-in: {text}"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(group: &str, role: Role, cameras: &[&str]) -> GroupMapping {
        GroupMapping {
            group: group.into(),
            role,
            cameras: cameras.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    fn complete() -> OidcConfig {
        OidcConfig {
            enabled: true,
            label: "Contoso".into(),
            issuer: "https://login.example.com/tenant/v2.0".into(),
            client_id: "neurowatch-desktop".into(),
            mappings: vec![mapping("Guards", Role::Viewer, &[])],
            ..OidcConfig::default()
        }
    }

    #[test]
    fn defaults_are_off_with_the_usual_scopes_and_trust_in_provider_mfa() {
        let config = OidcConfig::default();
        assert!(!config.enabled && config.is_default());
        assert_eq!(config.scope_param(), "openid profile email groups");
        assert_eq!(config.groups_claim, "groups");
        assert!(config.trust_provider_mfa && config.userinfo_groups);
        assert_eq!(config.recheck_interval_secs, 15 * 60);
        assert_eq!(config.display_label(), "Single sign-on");
        assert!(config.validate().is_ok(), "off and empty");
    }

    #[test]
    fn turned_on_settings_need_an_https_issuer_a_client_and_a_mapping() {
        assert!(complete().validate().is_ok());
        let cases: Vec<(OidcConfig, &str)> = vec![
            (
                OidcConfig {
                    issuer: String::new(),
                    ..complete()
                },
                "issuer",
            ),
            (
                OidcConfig {
                    issuer: "http://login.example.com".into(),
                    ..complete()
                },
                "https://",
            ),
            (
                OidcConfig {
                    issuer: "http://127.0.0.1:8080".into(),
                    ..complete()
                },
                "https://",
            ),
            (
                OidcConfig {
                    issuer: "https://user:pw@login.example.com".into(),
                    ..complete()
                },
                "user name",
            ),
            (
                OidcConfig {
                    issuer: "https://login.example.com/?tenant=1".into(),
                    ..complete()
                },
                "query",
            ),
            (
                OidcConfig {
                    issuer: "login.example.com".into(),
                    ..complete()
                },
                "https://",
            ),
            (
                OidcConfig {
                    client_id: " ".into(),
                    ..complete()
                },
                "client ID",
            ),
            (
                OidcConfig {
                    mappings: vec![],
                    ..complete()
                },
                "nobody could sign in",
            ),
            (
                OidcConfig {
                    mappings: vec![mapping(" ", Role::Viewer, &[])],
                    ..complete()
                },
                "needs a group",
            ),
            (
                OidcConfig {
                    scopes: vec!["openid".into(), "bad scope".into()],
                    ..complete()
                },
                "not a scope",
            ),
            (
                OidcConfig {
                    groups_claim: "my groups".into(),
                    ..complete()
                },
                "groups claim",
            ),
            (
                OidcConfig {
                    recheck_interval_secs: 30,
                    ..complete()
                },
                "Re-check",
            ),
            (
                OidcConfig {
                    fingerprint: "AB:CD".into(),
                    ..complete()
                },
                "SHA-256",
            ),
            (
                OidcConfig {
                    fingerprint: "ab".repeat(32),
                    ca_file: "/etc/ssl/ca.pem".into(),
                    ..complete()
                },
                "not both",
            ),
        ];
        for (config, says) in cases {
            let error = config.validate().unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
        // A wrong address is refused even while turned off.
        assert!(OidcConfig {
            enabled: false,
            ..OidcConfig {
                issuer: "http://login.example.com".into(),
                ..complete()
            }
        }
        .validate()
        .is_err());
    }

    #[test]
    fn changes_apply_field_by_field_and_openid_is_always_asked() {
        let base = complete();
        let next = base
            .with_changes(&json!({
                "issuer": " https://login.example.com/tenant/v2.0/ ",
                "scopes": "profile email offline_access profile",
                "mappings": [{"group": " IT ", "role": "admin", "cameras": ["x"]}],
                "groups_claim": "",
                "trust_provider_mfa": false,
            }))
            .unwrap();
        assert_eq!(next.issuer, "https://login.example.com/tenant/v2.0/");
        assert_eq!(
            next.scopes,
            vec!["openid", "profile", "email", "offline_access"]
        );
        assert_eq!(next.mappings[0], mapping("IT", Role::Admin, &[]));
        assert_eq!(next.groups_claim, "groups", "empty: the default");
        assert!(!next.trust_provider_mfa);
        assert_eq!(next.client_id, base.client_id, "untouched fields stay");
        assert!(base.with_changes(&json!({"enabled": "yes"})).is_err());
        assert!(base.with_changes(&json!({"scopes": 5})).is_err());
        // The secret goes elsewhere only when the issuer or client changes.
        assert!(!base.secret_goes_elsewhere(&next), "a trailing slash");
        assert!(!base.secret_goes_elsewhere(&OidcConfig {
            label: "Other".into(),
            ..base.clone()
        }));
        assert!(base.secret_goes_elsewhere(&OidcConfig {
            issuer: "https://evil.example".into(),
            ..base.clone()
        }));
        assert!(base.secret_goes_elsewhere(&OidcConfig {
            client_id: "other".into(),
            ..base.clone()
        }));
    }

    #[test]
    fn the_view_never_holds_the_client_secret() {
        let config = OidcConfig {
            client_secret: Some(SealedSecret {
                v: 1,
                key_id: "00".into(),
                nonce: "n".into(),
                data: "d".into(),
            }),
            ..complete()
        };
        let view = config.view();
        assert_eq!(view["has_client_secret"], true);
        assert_eq!(view["redirect_uri"], "http://127.0.0.1/callback");
        let text = view.to_string();
        for hidden in ["\"client_secret\"", "\"nonce\"", "\"data\"", "key_id"] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }

    #[test]
    fn groups_come_from_lists_paths_or_delimited_text() {
        let claims = json!({
            "groups": ["Guards", " Admins ", 42, {"x": 1}, ""],
            "csv": "Guards, Night Shift Admins",
            "realm_access": {"roles": ["operators"]},
            "https://example.com/groups": ["namespaced"],
        });
        let claims = claims.as_object().unwrap();
        assert_eq!(
            groups_of(claim(claims, "groups").unwrap()),
            vec!["Guards", "Admins", "42"]
        );
        assert_eq!(
            groups_of(claim(claims, "csv").unwrap()),
            vec!["Guards", "Night", "Shift", "Admins"]
        );
        assert_eq!(
            groups_of(claim(claims, "realm_access.roles").unwrap()),
            vec!["operators"]
        );
        assert_eq!(
            groups_of(claim(claims, "https://example.com/groups").unwrap()),
            vec!["namespaced"]
        );
        assert!(claim(claims, "missing.path").is_none());
    }

    #[test]
    fn groups_are_matched_whole_and_the_highest_role_wins() {
        let mappings = vec![
            mapping("Guards", Role::Viewer, &["gate"]),
            mapping("/night", Role::Operator, &["yard"]),
            mapping("9f3c-admins", Role::Admin, &["ignored"]),
        ];
        let groups = |list: &[&str]| list.iter().map(|g| (*g).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            resolve(&mappings, &groups(&["guards"])),
            Some(Grant {
                role: Role::Viewer,
                cameras: vec!["gate".into()]
            })
        );
        assert_eq!(
            resolve(&mappings, &groups(&["Guards", "/night"])).map(|g| g.role),
            Some(Role::Operator)
        );
        assert_eq!(
            resolve(&mappings, &groups(&["Guards", "9F3C-ADMINS"])),
            Some(Grant {
                role: Role::Admin,
                cameras: vec![]
            })
        );
        // Whole names only: no partial or DN-style matches.
        assert_eq!(resolve(&mappings, &groups(&["Guards-old", "night"])), None);
        assert_eq!(resolve(&mappings, &[]), None);
    }

    #[test]
    fn mfa_is_what_amr_says() {
        let list = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        for proves in [
            &["pwd", "mfa"][..],
            &["otp"],
            &["hwk"],
            &["swk"],
            &["fido"],
            &["sms"],
            &["TOTP"],
            &["webauthn"],
        ] {
            assert!(amr_shows_mfa(&list(proves)), "{proves:?}");
        }
        for not in [&["pwd"][..], &["kba"], &[]] {
            assert!(!amr_shows_mfa(&list(not)), "{not:?}");
        }
        let claims = json!({"amr": "mfa"});
        assert_eq!(amr_of(claims.as_object().unwrap()), vec!["mfa"]);
    }

    #[test]
    fn identities_take_the_configured_name_then_email_then_subject() {
        let config = OidcConfig::default();
        let claims = json!({
            "sub": "248289761001",
            "preferred_username": "Ann.Lee",
            "email": "ann@example.com",
            "name": "Ann Lee",
            "groups": ["Guards"],
            "amr": ["pwd", "otp"],
        });
        let id = identity_of(&config, claims.as_object().unwrap()).unwrap();
        assert_eq!(id.username, "oidc:ann.lee");
        assert_eq!(id.subject, "248289761001");
        assert_eq!(
            (id.display_name.as_str(), id.email.as_str()),
            ("Ann Lee", "ann@example.com")
        );
        assert_eq!(id.groups, vec!["Guards"]);
        assert!(amr_shows_mfa(&id.amr));
        let only_email = json!({"sub": "1", "email": "bo@example.com"});
        assert_eq!(
            identity_of(&config, only_email.as_object().unwrap())
                .unwrap()
                .username,
            "oidc:bo@example.com"
        );
        let bare = json!({"sub": "abc", "preferred_username": "bad\nname"});
        assert_eq!(
            identity_of(&config, bare.as_object().unwrap())
                .unwrap()
                .username,
            "oidc:abc"
        );
        assert!(identity_of(&config, json!({}).as_object().unwrap()).is_err());
        // Never a local name, nor a directory one.
        assert!(!crate::accounts::valid_username("oidc:ann"));
        assert!(is_oidc_name("OIDC:ann") && !is_oidc_name("directory:ann"));
    }

    #[test]
    fn tokens_never_print() {
        let tokens = Tokens {
            access_token: Zeroizing::new("access-secret".into()),
            refresh_token: Some(Zeroizing::new("refresh-secret".into())),
            access_expires: None,
        };
        let text = format!("{tokens:?}");
        assert!(!text.contains("secret"), "{text}");
    }
}
