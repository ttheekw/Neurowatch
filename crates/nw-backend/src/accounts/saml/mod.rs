//! Single sign-on with SAML 2.0: accounts of an identity provider (IdP) on
//! this recorder.
//!
//! Off by default (`accounts.saml.enabled`), and used only while local
//! sign-in is required (`accounts.enabled`). With it on, the sign-in card
//! offers "Sign in with <IdP>": the desktop app opens the IdP's sign-in page
//! in the system browser with this recorder's `AuthnRequest`
//! ([`request`], HTTP-Redirect binding), and the IdP's browser page posts
//! its signed answer back to a loopback address on this computer
//! ([`acs`], HTTP-POST binding) that listens only while that sign-in waits.
//! The waiting sign-ins are kept as OpenID Connect's are
//! ([`crate::accounts::oidc::flow::Flows`]): the flow's random `state` is
//! the `RelayState`, and the request's ID is `_` and its `nonce`.
//!
//! - **Pure Rust, no C library.** XML is read with `roxmltree` without DTDs
//!   or entities ([`xml`]); signatures are checked by this module's own
//!   exclusive canonicalization ([`c14n`]) and enveloped XML Signature
//!   verification ([`dsig`]) with `ring`, against the configured IdP
//!   certificates only ([`x509`]).
//! - **Strict checks** ([`response`]): one assertion, signatures only where
//!   they belong and covering their own parent, IDs unique in the whole
//!   document, status, issuer, `InResponseTo`, `Destination`, `Recipient`,
//!   audience and times; everything read comes from the verified assertion.
//!   Each assertion is accepted once ([`replay`]).
//! - **Who may sign in, as what.** The same ordered group → role mappings as
//!   directory and OpenID Connect sign-in: of the groups the configured
//!   attribute names, the highest mapped role wins; no mapped group, no
//!   sign-in.
//! - **Created on first sign-in.** A user gets a record in
//!   `accounts.saml_users` ([`SamlUser`]) bound to the IdP's entity ID and
//!   their `NameID`, named `saml:<their name>` everywhere on this recorder (a
//!   local name cannot contain `:`). Role, cameras and names are read again
//!   at every sign-in.
//! - **Two-step sign-in.** With "Trust the provider's MFA" on (the default),
//!   a user whose assertion says the IdP checked a second factor
//!   ([`MFA_CONTEXTS`]) is not asked for NeuroWatch's own code. Otherwise a
//!   user who turned on NeuroWatch's two-step sign-in gives a code after the
//!   IdP, as a local user does.
//! - **Session.** A session ends at the assertion's `SessionNotOnOrAfter`,
//!   or after the configured longest session, whichever comes first (and
//!   after 12 hours without a request, as every session). SAML has no
//!   re-check: an IdP change reaches the recorder at the next sign-in.
//! - **No secret.** The recorder sends unsigned requests and keeps only the
//!   IdP's public certificates: nothing here is a secret.
//!
//! At least one local admin account must exist while SAML is on, so an
//! admin can always sign in when the IdP cannot be reached.

pub mod acs;
pub mod c14n;
pub mod dsig;
pub mod expiry;
pub mod metadata;
pub mod replay;
pub mod request;
pub mod response;
#[cfg(test)]
pub mod testkit;
pub mod x509;
pub mod xml;

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::OffsetDateTime;

use super::directory::{self, GroupMapping};
use super::two_step::TwoStep;
use super::Role;
use response::Assertion;

/// What a SAML user's name starts with on this recorder.
pub const PREFIX: &str = "saml:";
/// What the sign-in card calls the IdP when it has no name.
pub const DEFAULT_LABEL: &str = "SAML single sign-on";
pub const DEFAULT_SP_ENTITY_ID: &str = "urn:neurowatch:recorder";
pub const DEFAULT_GROUPS_ATTRIBUTE: &str = "groups";
pub const DEFAULT_EMAIL_ATTRIBUTE: &str = "email";
pub const DEFAULT_DISPLAY_NAME_ATTRIBUTE: &str = "displayName";
/// Microsoft Entra ID's and AD FS's groups claim.
pub const MICROSOFT_GROUPS_ATTRIBUTE: &str =
    "http://schemas.microsoft.com/ws/2008/06/identity/claims/groups";
/// Microsoft Entra ID's attribute listing how the user signed in.
pub const MICROSOFT_AUTHN_METHODS: &str =
    "http://schemas.microsoft.com/claims/authnmethodsreferences";
/// A port many IdP admins register for desktop apps (any free one works).
pub const SUGGESTED_ACS_PORT: u16 = 8485;
/// The longest session, by default and at most.
pub const DEFAULT_MAX_SESSION_SECS: u64 = 12 * 60 * 60;
pub const MIN_MAX_SESSION_SECS: u64 = 5 * 60;
pub const MAX_MAX_SESSION_SECS: u64 = 7 * 24 * 60 * 60;
/// Users with a record on this recorder.
pub const MAX_SAML_USERS: usize = 1000;
/// Longest name taken from an assertion, in characters.
pub const MAX_NAME: usize = 256;
const MAX_TEXT: usize = 1024;
/// Most groups read from one user's assertion.
pub const MAX_GROUPS: usize = 1000;

/// Authentication contexts (`AuthnContextClassRef`), and Entra ID
/// `authnmethodsreferences` values, that say the IdP checked more than a
/// password.
pub const MFA_CONTEXTS: &[&str] = &[
    "urn:oasis:names:tc:SAML:2.0:ac:classes:TimeSyncToken",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorContract",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorUnregistered",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:SmartcardPKI",
    "urn:oasis:names:tc:SAML:2.0:ac:classes:SoftwarePKI",
    "https://refeds.org/profile/mfa",
    "http://schemas.microsoft.com/claims/multipleauthn",
];

/// The `accounts.saml` section of the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SamlConfig {
    pub enabled: bool,
    /// What the sign-in card calls the IdP; empty: [`DEFAULT_LABEL`].
    pub label: String,
    /// This recorder's name at the IdP (the audience of its assertions).
    pub sp_entity_id: String,
    /// The ACS listener's port on `127.0.0.1`; 0: a free one each time.
    pub acs_port: u16,
    pub idp_entity_id: String,
    /// The IdP's HTTP-Redirect sign-in address (`https://`).
    pub sso_url: String,
    /// The IdP's signing certificates (PEM): a signature made with any of
    /// them is accepted (several during a rotation).
    pub idp_certificates: Vec<String>,
    /// Where the IdP publishes its metadata (`https://`), for Import and Test.
    pub metadata_url: String,
    /// The metadata address's CA certificate file, or its certificate's
    /// SHA-256 fingerprint.
    pub ca_file: String,
    pub fingerprint: String,
    /// A `NameIDPolicy` format to ask for; empty: the IdP's choice.
    pub name_id_format: String,
    /// The attribute naming the user here; empty: the `NameID`.
    pub username_attribute: String,
    pub groups_attribute: String,
    pub email_attribute: String,
    pub display_name_attribute: String,
    pub mappings: Vec<GroupMapping>,
    /// Skip NeuroWatch's own two-step sign-in when the assertion says the
    /// IdP checked a second factor.
    pub trust_provider_mfa: bool,
    /// The longest session, in seconds (the IdP's `SessionNotOnOrAfter`
    /// ends it sooner).
    pub max_session_secs: u64,
}

impl Default for SamlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            label: String::new(),
            sp_entity_id: DEFAULT_SP_ENTITY_ID.into(),
            acs_port: 0,
            idp_entity_id: String::new(),
            sso_url: String::new(),
            idp_certificates: Vec::new(),
            metadata_url: String::new(),
            ca_file: String::new(),
            fingerprint: String::new(),
            name_id_format: String::new(),
            username_attribute: String::new(),
            groups_attribute: DEFAULT_GROUPS_ATTRIBUTE.into(),
            email_attribute: DEFAULT_EMAIL_ATTRIBUTE.into(),
            display_name_attribute: DEFAULT_DISPLAY_NAME_ATTRIBUTE.into(),
            mappings: Vec::new(),
            trust_provider_mfa: true,
            max_session_secs: DEFAULT_MAX_SESSION_SECS,
        }
    }
}

fn plain_text(value: &str, what: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(format!("{what} is too long or has control characters"));
    }
    Ok(())
}

/// `url` as an `https://` address, or why it cannot be one (OpenID
/// Connect's rules: no user, password or fragment).
pub fn https_url(url: &str, what: &str) -> Result<url::Url, String> {
    crate::accounts::oidc::https_url(url, what)
}

/// An attribute name: not empty, no control characters (URIs allowed).
fn valid_attribute_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 256 && !name.chars().any(|c| c.is_control())
}

impl SamlConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The IdP's name at sign-in.
    pub fn display_label(&self) -> &str {
        let label = self.label.trim();
        if label.is_empty() {
            DEFAULT_LABEL
        } else {
            label
        }
    }

    /// The SP entity ID in use.
    pub fn sp_entity(&self) -> &str {
        let id = self.sp_entity_id.trim();
        if id.is_empty() {
            DEFAULT_SP_ENTITY_ID
        } else {
            id
        }
    }

    /// The ACS address to register with the IdP: with the fixed port, or
    /// without one (a free port is added at each sign-in).
    pub fn acs_url_hint(&self) -> String {
        if self.acs_port == 0 {
            format!("http://127.0.0.1{}", acs::ACS_PATH)
        } else {
            acs::acs_url(self.acs_port)
        }
    }

    /// The IdP certificates, read.
    pub fn certificates(&self) -> Result<Vec<x509::Certificate>, String> {
        let mut all = Vec::new();
        for text in &self.idp_certificates {
            all.extend(x509::parse_text(text)?);
        }
        if all.len() > x509::MAX_CERTIFICATES {
            return Err(format!(
                "At most {} IdP certificates",
                x509::MAX_CERTIFICATES
            ));
        }
        Ok(all)
    }

    /// The longest session.
    pub fn max_session(&self) -> Duration {
        Duration::from_secs(
            self.max_session_secs
                .clamp(MIN_MAX_SESSION_SECS, MAX_MAX_SESSION_SECS),
        )
    }

    /// Why these settings cannot be saved, or `Ok`. Every field is checked
    /// for its form; turned on, everything sign-in needs must be there.
    pub fn validate(&self) -> Result<(), String> {
        plain_text(&self.label, "The name shown at sign-in", 64)?;
        plain_text(&self.sp_entity_id, "The SP entity ID", MAX_TEXT)?;
        plain_text(&self.idp_entity_id, "The IdP entity ID", MAX_TEXT)?;
        plain_text(&self.sso_url, "The IdP sign-in address", MAX_TEXT)?;
        plain_text(&self.metadata_url, "The metadata address", MAX_TEXT)?;
        plain_text(&self.ca_file, "The CA certificate file", MAX_TEXT)?;
        plain_text(&self.name_id_format, "The NameID format", 256)?;
        directory::tls::check_trust_of(&self.ca_file, &self.fingerprint)?;
        if !self.sso_url.trim().is_empty() {
            https_url(&self.sso_url, "The IdP sign-in address")?;
        }
        if !self.metadata_url.trim().is_empty() {
            https_url(&self.metadata_url, "The metadata address")?;
        }
        if self.acs_port != 0 && self.acs_port < 1024 {
            return Err("Use a fixed ACS port from 1024 to 65535, or 0 for any free port".into());
        }
        if !self.username_attribute.trim().is_empty()
            && !valid_attribute_name(&self.username_attribute)
        {
            return Err("The user name attribute's name is not valid".into());
        }
        for (name, what) in [
            (&self.groups_attribute, "groups"),
            (&self.email_attribute, "email"),
            (&self.display_name_attribute, "display name"),
        ] {
            if !valid_attribute_name(name) {
                return Err(format!("Enter the {what} attribute's name"));
            }
        }
        if !(MIN_MAX_SESSION_SECS..=MAX_MAX_SESSION_SECS).contains(&self.max_session_secs) {
            return Err("Sessions may last from 5 minutes to 7 days".into());
        }
        let certificates = self
            .certificates()
            .map_err(|e| format!("An IdP certificate cannot be used: {e}"))?;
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
        if self.idp_entity_id.trim().is_empty() {
            return Err("Enter the IdP entity ID (or import the IdP's metadata)".into());
        }
        if self.sso_url.trim().is_empty() {
            return Err("Enter the IdP sign-in address (https://…)".into());
        }
        if certificates.is_empty() {
            return Err("Add the IdP's signing certificate (or import the IdP's metadata)".into());
        }
        if self.mappings.is_empty() {
            return Err("Map at least one IdP group to a role, or nobody could sign in".into());
        }
        Ok(())
    }

    /// The settings as an admin sees them (nothing here is secret), with
    /// the certificates described.
    pub fn view(&self) -> Value {
        let now = OffsetDateTime::now_utc();
        let certificates: Vec<Value> = self
            .certificates()
            .map(|all| all.iter().map(|c| c.summary(now)).collect())
            .unwrap_or_default();
        json!({
            "enabled": self.enabled,
            "label": self.label,
            "sp_entity_id": self.sp_entity_id,
            "acs_port": self.acs_port,
            "acs_url": self.acs_url_hint(),
            "idp_entity_id": self.idp_entity_id,
            "sso_url": self.sso_url,
            "idp_certificates": self.idp_certificates,
            "certificates": certificates,
            "metadata_url": self.metadata_url,
            "ca_file": self.ca_file,
            "fingerprint": self.fingerprint,
            "name_id_format": self.name_id_format,
            "username_attribute": self.username_attribute,
            "groups_attribute": self.groups_attribute,
            "email_attribute": self.email_attribute,
            "display_name_attribute": self.display_name_attribute,
            "mappings": self.mappings,
            "trust_provider_mfa": self.trust_provider_mfa,
            "max_session_secs": self.max_session_secs,
        })
    }

    /// The fields an audit entry compares (certificates by fingerprint).
    pub fn audit_view(&self) -> Value {
        let mut view = self.view();
        let fingerprints: Vec<String> = self
            .certificates()
            .map(|all| all.iter().map(x509::Certificate::fingerprint).collect())
            .unwrap_or_default();
        if let Some(object) = view.as_object_mut() {
            object.remove("certificates");
            object.remove("acs_url");
            object.insert("idp_certificates".into(), json!(fingerprints));
        }
        view
    }

    /// `self` with the fields `changes` (an `accounts.saml.set` or
    /// `accounts.saml.test` request) sets.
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
        text("sp_entity_id", &mut next.sp_entity_id)?;
        text("idp_entity_id", &mut next.idp_entity_id)?;
        text("sso_url", &mut next.sso_url)?;
        text("metadata_url", &mut next.metadata_url)?;
        text("ca_file", &mut next.ca_file)?;
        text("fingerprint", &mut next.fingerprint)?;
        text("name_id_format", &mut next.name_id_format)?;
        text("username_attribute", &mut next.username_attribute)?;
        text("groups_attribute", &mut next.groups_attribute)?;
        text("email_attribute", &mut next.email_attribute)?;
        text("display_name_attribute", &mut next.display_name_attribute)?;
        flag("trust_provider_mfa", &mut next.trust_provider_mfa)?;
        if let Some(value) = changes.get("acs_port").filter(|v| !v.is_null()) {
            next.acs_port = value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .ok_or("'acs_port' must be a port number (0 for any free port)")?;
        }
        if let Some(value) = changes.get("max_session_secs").filter(|v| !v.is_null()) {
            next.max_session_secs = value
                .as_u64()
                .ok_or("'max_session_secs' must be a whole number of seconds")?;
        }
        if let Some(value) = changes.get("idp_certificates").filter(|v| !v.is_null()) {
            // A list of PEM texts, or one text with every certificate.
            let texts: Vec<String> = match value {
                Value::String(text) => vec![text.clone()],
                _ => serde_json::from_value(value.clone())
                    .map_err(|_| "'idp_certificates' must be a list of PEM certificates")?,
            };
            let mut pems: Vec<String> = Vec::new();
            for text in &texts {
                for certificate in x509::parse_text(text)
                    .map_err(|e| format!("An IdP certificate cannot be used: {e}"))?
                {
                    let pem = certificate.pem();
                    if !pems.contains(&pem) {
                        pems.push(pem);
                    }
                }
            }
            next.idp_certificates = pems;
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
        if next.sp_entity_id.is_empty() {
            next.sp_entity_id = DEFAULT_SP_ENTITY_ID.into();
        }
        for (field, default) in [
            (&mut next.groups_attribute, DEFAULT_GROUPS_ATTRIBUTE),
            (&mut next.email_attribute, DEFAULT_EMAIL_ATTRIBUTE),
            (
                &mut next.display_name_attribute,
                DEFAULT_DISPLAY_NAME_ATTRIBUTE,
            ),
        ] {
            if field.is_empty() {
                *field = default.into();
            }
        }
        Ok(next)
    }
}

/// A SAML user as this recorder keeps them (made at their first sign-in).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamlUser {
    /// `saml:<name>`, in lower case.
    pub username: String,
    /// The IdP's entity ID when they signed in.
    pub idp_entity_id: String,
    /// Their `NameID` at that IdP: who they are, whatever their name.
    pub name_id: String,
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

impl SamlUser {
    pub fn view(&self) -> Value {
        json!({
            "username": self.username,
            "display_name": self.display_name,
            "email": self.email,
            "role": self.role,
            "cameras": if self.role == Role::Admin { Vec::new() } else { self.cameras.clone() },
            "two_step": self.two_step.is_some(),
            "source": "saml",
        })
    }
}

/// The name an IdP's user has on this recorder.
pub fn qualified(login: &str) -> String {
    format!("{PREFIX}{}", login.trim().to_lowercase())
}

pub fn is_saml_name(name: &str) -> bool {
    name.get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
}

/// Who signed in, from their verified assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name_id: String,
    /// `saml:<name>`.
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub groups: Vec<String>,
    /// Whether the IdP says it checked a second factor.
    pub mfa: bool,
}

fn short_text(values: &[String]) -> Option<String> {
    let text = values.first()?.trim();
    (!text.is_empty() && text.chars().count() <= MAX_NAME && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

/// Whether `assertion` says the IdP checked a second factor: its
/// `AuthnContextClassRef`, or Entra ID's `authnmethodsreferences`.
pub fn assertion_shows_mfa(assertion: &Assertion) -> bool {
    let known = |value: &str| {
        MFA_CONTEXTS
            .iter()
            .any(|c| c.eq_ignore_ascii_case(value.trim()))
    };
    known(&assertion.authn_context)
        || assertion
            .values(MICROSOFT_AUTHN_METHODS)
            .iter()
            .any(|v| known(v))
}

/// The identity in a verified assertion.
pub fn identity_of(config: &SamlConfig, assertion: &Assertion) -> Identity {
    let login = short_text(&assertion.values(&config.username_attribute))
        .unwrap_or_else(|| assertion.name_id.clone());
    let mut groups: Vec<String> = assertion
        .values(&config.groups_attribute)
        .into_iter()
        .filter(|g| !g.is_empty())
        .collect();
    groups.truncate(MAX_GROUPS);
    let email = short_text(&assertion.values(&config.email_attribute)).unwrap_or_else(|| {
        if assertion.name_id_format.ends_with(":emailAddress") {
            assertion.name_id.clone()
        } else {
            String::new()
        }
    });
    Identity {
        name_id: assertion.name_id.clone(),
        username: qualified(&login),
        display_name: short_text(&assertion.values(&config.display_name_attribute))
            .unwrap_or_default(),
        email,
        groups,
        mfa: assertion_shows_mfa(assertion),
    }
}

/// When a sign-in's session must end: at the IdP's `SessionNotOnOrAfter`
/// or after the longest session, whichever is first. The reason is the
/// audit log's when it ends.
pub fn session_end(
    config: &SamlConfig,
    assertion: &Assertion,
    now: OffsetDateTime,
) -> (Duration, &'static str) {
    let longest = config.max_session();
    match assertion.session_not_on_or_after {
        Some(end) => {
            let left = Duration::try_from(end - now).unwrap_or(Duration::ZERO);
            if left < longest {
                (left, "session_not_on_or_after")
            } else {
                (longest, "max_session")
            }
        }
        None => (longest, "max_session"),
    }
}

/// Why a SAML sign-in, test or import failed. Messages are for admins and
/// logs: they never hold an assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SamlError {
    /// The settings are incomplete or wrong.
    Settings(String),
    /// The response could not be read, or is not shaped as SAML allows.
    Malformed(String),
    /// A signature is missing, misplaced or wrong.
    Signature(String),
    /// The IdP refused the sign-in (its status).
    Status {
        code: String,
        detail: Option<String>,
        message: Option<String>,
    },
    /// The assertion is not for this recorder or this sign-in.
    Invalid(String),
    /// The assertion's times do not hold now.
    Time(String),
    /// The assertion was used before.
    Replayed,
    /// The metadata address could not be reached.
    Unreachable(String),
    Tls(String),
    /// The metadata address answered something unusable.
    Metadata(String),
}

impl SamlError {
    /// A short code for the audit log.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Settings(_) => "saml_settings",
            Self::Malformed(_) => "invalid_response",
            Self::Signature(_) => "invalid_signature",
            Self::Status { .. } => "idp_refused",
            Self::Invalid(_) => "invalid_assertion",
            Self::Time(_) => "assertion_time",
            Self::Replayed => "assertion_replayed",
            Self::Unreachable(_) => "metadata_unreachable",
            Self::Tls(_) => "metadata_tls",
            Self::Metadata(_) => "metadata_error",
        }
    }
}

impl fmt::Display for SamlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(text) | Self::Tls(text) => f.write_str(text),
            Self::Malformed(text) => write!(f, "The SAML response was refused: {text}"),
            Self::Signature(text) => write!(f, "The SAML response's signature was refused: {text}"),
            Self::Status {
                code,
                detail,
                message,
            } => {
                write!(f, "The IdP refused the sign-in ({code}")?;
                if let Some(detail) = detail {
                    write!(f, ", {detail}")?;
                }
                f.write_str(")")?;
                if let Some(message) = message {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::Invalid(text) => write!(f, "The SAML assertion was refused: {text}"),
            Self::Time(text) => write!(f, "The SAML assertion was refused: {text}"),
            Self::Replayed => f.write_str("The SAML assertion was already used"),
            Self::Unreachable(text) => write!(f, "The metadata address cannot be reached: {text}"),
            Self::Metadata(text) => write!(f, "The IdP metadata cannot be used: {text}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testkit::Signer;

    fn mapping(group: &str, role: Role) -> GroupMapping {
        GroupMapping {
            group: group.into(),
            role,
            cameras: vec![],
        }
    }

    fn complete() -> SamlConfig {
        SamlConfig {
            enabled: true,
            label: "Contoso".into(),
            idp_entity_id: "https://sts.example.com/idp".into(),
            sso_url: "https://sts.example.com/sso".into(),
            idp_certificates: vec![Signer::rsa().pem],
            mappings: vec![mapping("Guards", Role::Viewer)],
            ..SamlConfig::default()
        }
    }

    fn assertion() -> Assertion {
        Assertion {
            id: "_a".into(),
            name_id: "Ann@Example.com".into(),
            name_id_format: "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress".into(),
            attributes: vec![
                response::Attribute {
                    name: MICROSOFT_GROUPS_ATTRIBUTE.into(),
                    friendly_name: String::new(),
                    values: vec!["9f3c-guid".into(), "Guards".into()],
                },
                response::Attribute {
                    name: "urn:oid:2.16.840.1.113730.3.1.241".into(),
                    friendly_name: "displayName".into(),
                    values: vec!["Ann Lee".into()],
                },
            ],
            authn_context: "urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport"
                .into(),
            session_not_on_or_after: None,
            valid_until: OffsetDateTime::now_utc(),
            assertion_signed: true,
        }
    }

    #[test]
    fn defaults_are_off_and_complete_settings_validate() {
        let config = SamlConfig::default();
        assert!(!config.enabled && config.is_default());
        assert!(config.validate().is_ok());
        assert_eq!(config.display_label(), "SAML single sign-on");
        assert_eq!(config.sp_entity(), DEFAULT_SP_ENTITY_ID);
        assert_eq!(config.acs_url_hint(), "http://127.0.0.1/saml/acs");
        assert!(config.trust_provider_mfa);
        assert!(complete().validate().is_ok());
        let fixed = SamlConfig {
            acs_port: 8485,
            ..complete()
        };
        assert_eq!(fixed.acs_url_hint(), "http://127.0.0.1:8485/saml/acs");
    }

    #[test]
    fn turned_on_settings_need_an_idp_a_certificate_and_a_mapping() {
        let cases: Vec<(SamlConfig, &str)> = vec![
            (
                SamlConfig {
                    idp_entity_id: " ".into(),
                    ..complete()
                },
                "entity ID",
            ),
            (
                SamlConfig {
                    sso_url: String::new(),
                    ..complete()
                },
                "sign-in address",
            ),
            (
                SamlConfig {
                    sso_url: "http://sts.example.com/sso".into(),
                    ..complete()
                },
                "https://",
            ),
            (
                SamlConfig {
                    idp_certificates: vec![],
                    ..complete()
                },
                "certificate",
            ),
            (
                SamlConfig {
                    idp_certificates: vec!["junk".into()],
                    ..complete()
                },
                "cannot be used",
            ),
            (
                SamlConfig {
                    mappings: vec![],
                    ..complete()
                },
                "nobody could sign in",
            ),
            (
                SamlConfig {
                    mappings: vec![mapping(" ", Role::Viewer)],
                    ..complete()
                },
                "needs a group",
            ),
            (
                SamlConfig {
                    acs_port: 80,
                    ..complete()
                },
                "1024",
            ),
            (
                SamlConfig {
                    max_session_secs: 60,
                    ..complete()
                },
                "5 minutes",
            ),
            (
                SamlConfig {
                    groups_attribute: " ".into(),
                    ..complete()
                },
                "groups attribute",
            ),
            (
                SamlConfig {
                    metadata_url: "http://x.example".into(),
                    ..complete()
                },
                "https://",
            ),
            (
                SamlConfig {
                    fingerprint: "ab".repeat(32),
                    ca_file: "ca.pem".into(),
                    ..complete()
                },
                "not both",
            ),
        ];
        for (config, says) in cases {
            let error = config.validate().unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
    }

    #[test]
    fn changes_apply_field_by_field_and_certificates_are_normalized() {
        let signer = Signer::p256();
        let next = complete()
            .with_changes(&json!({
                "idp_certificates": testkit::bare(&signer.pem),
                "acs_port": 8485,
                "groups_attribute": "",
                "mappings": [{"group": " IT ", "role": "admin", "cameras": ["x"]}],
                "trust_provider_mfa": false,
                "max_session_secs": 3600,
            }))
            .unwrap();
        assert_eq!(next.idp_certificates.len(), 1);
        assert!(next.idp_certificates[0].starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert_eq!(next.acs_port, 8485);
        assert_eq!(next.groups_attribute, "groups", "empty: the default");
        assert_eq!(next.mappings[0], mapping("IT", Role::Admin));
        assert!(!next.trust_provider_mfa);
        assert_eq!(next.max_session(), Duration::from_secs(3600));
        assert_eq!(next.label, "Contoso", "untouched fields stay");
        for bad in [
            json!({"acs_port": 70000}),
            json!({"enabled": "yes"}),
            json!({"idp_certificates": ["junk"]}),
            json!({"idp_certificates": 5}),
            json!({"mappings": [{"group": "x", "role": "boss"}]}),
        ] {
            assert!(complete().with_changes(&bad).is_err(), "{bad}");
        }
        let view = next.view();
        assert_eq!(view["certificates"][0]["key"], "ECDSA P-256");
        assert_eq!(view["acs_url"], "http://127.0.0.1:8485/saml/acs");
        let audit = next.audit_view();
        assert!(audit["idp_certificates"][0].as_str().unwrap().contains(':'));
    }

    #[test]
    fn identities_take_the_name_id_attributes_and_mfa() {
        let config = SamlConfig {
            groups_attribute: MICROSOFT_GROUPS_ATTRIBUTE.into(),
            ..complete()
        };
        let id = identity_of(&config, &assertion());
        assert_eq!(id.username, "saml:ann@example.com");
        assert_eq!(id.name_id, "Ann@Example.com");
        assert_eq!(id.display_name, "Ann Lee", "found by friendly name");
        assert_eq!(id.email, "Ann@Example.com", "from an email NameID");
        assert_eq!(id.groups, vec!["9f3c-guid", "Guards"]);
        assert!(!id.mfa, "a password only");
        let named = SamlConfig {
            username_attribute: "displayName".into(),
            ..config.clone()
        };
        assert_eq!(identity_of(&named, &assertion()).username, "saml:ann lee");
        // Never a local, directory or OpenID Connect name.
        assert!(!crate::accounts::valid_username("saml:ann"));
        assert!(is_saml_name("SAML:ann") && !is_saml_name("oidc:ann"));
    }

    #[test]
    fn mfa_is_what_the_authentication_context_says() {
        for context in MFA_CONTEXTS {
            let a = Assertion {
                authn_context: (*context).into(),
                ..assertion()
            };
            assert!(assertion_shows_mfa(&a), "{context}");
        }
        let mut entra = assertion();
        entra.attributes.push(response::Attribute {
            name: MICROSOFT_AUTHN_METHODS.into(),
            friendly_name: String::new(),
            values: vec![
                "http://schemas.microsoft.com/ws/2008/06/identity/authenticationmethod/password"
                    .into(),
                "http://schemas.microsoft.com/claims/multipleauthn".into(),
            ],
        });
        assert!(assertion_shows_mfa(&entra));
        for not in [
            "urn:oasis:names:tc:SAML:2.0:ac:classes:Password",
            "urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport",
            "urn:oasis:names:tc:SAML:2.0:ac:classes:unspecified",
            "",
        ] {
            let a = Assertion {
                authn_context: not.into(),
                ..assertion()
            };
            assert!(!assertion_shows_mfa(&a), "{not}");
        }
    }

    #[test]
    fn sessions_end_at_the_idps_end_or_the_longest_session() {
        let now = OffsetDateTime::now_utc();
        let config = SamlConfig {
            max_session_secs: 3600,
            ..complete()
        };
        let soon = Assertion {
            session_not_on_or_after: Some(now + time::Duration::minutes(20)),
            ..assertion()
        };
        let (left, reason) = session_end(&config, &soon, now);
        assert_eq!((left.as_secs(), reason), (1200, "session_not_on_or_after"));
        let late = Assertion {
            session_not_on_or_after: Some(now + time::Duration::days(3)),
            ..assertion()
        };
        assert_eq!(
            session_end(&config, &late, now),
            (Duration::from_secs(3600), "max_session")
        );
        assert_eq!(
            session_end(&config, &assertion(), now),
            (Duration::from_secs(3600), "max_session")
        );
    }

    #[test]
    fn errors_have_audit_codes_and_plain_messages() {
        let refused = SamlError::Status {
            code: "Responder".into(),
            detail: Some("AuthnFailed".into()),
            message: Some("User cancelled".into()),
        };
        assert_eq!(refused.reason(), "idp_refused");
        assert_eq!(
            refused.to_string(),
            "The IdP refused the sign-in (Responder, AuthnFailed): User cancelled"
        );
        assert_eq!(SamlError::Replayed.reason(), "assertion_replayed");
    }
}
