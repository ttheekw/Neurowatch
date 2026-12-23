//! Local accounts: who may use this recorder through its IPC, and how much.
//!
//! Off by default: the IPC is then open to its callers as before (the Unix
//! socket is owner-only; a TCP endpoint needs this user's token). Turned on
//! (`accounts.enabled`), every request needs a session from `auth.login`,
//! except a few status reads (the tray's) and the sign-in itself, and each
//! user's role and cameras limit what they may do and see ([`access`]).
//!
//! Roles: a **viewer** watches live video and recordings and reviews events;
//! an **operator** also steers cameras (PTZ), bookmarks, exports clips and
//! starts or stops recording; an **admin** changes settings, cameras, alerts
//! and accounts. A user may be limited to some cameras (not admins).
//!
//! Passwords are stored as PBKDF2-HMAC-SHA256 hashes with a random salt.
//! These accounts guard the recorder's IPC (the desktop app, a TCP endpoint),
//! not the files of the operating-system user it runs as: that user can still
//! edit the configuration, e.g. to turn accounts off after losing the last
//! admin password, or remove a user's `two_step` block after losing the last
//! admin's phone and recovery codes (with the recorder stopped: it rewrites
//! the file on its next save).
//!
//! Two-step sign-in ([`two_step`]) is each user's own choice, off until they
//! turn it on. Their password then gives no session by itself: it gives a
//! short-lived challenge ([`Sessions::start_challenge`]) that a code from an
//! authenticator app or a recovery code turns into a session. The secret is
//! sealed under a key file next to the configuration
//! (`accounts/two-step.key`); if that key is missing or changed, codes for
//! those users cannot be checked and are refused (fail closed) until an admin
//! resets their two-step sign-in. Recovery codes do not need the key.
//!
//! Directory sign-in ([`directory`], LDAP and Active Directory) is off by
//! default. Its users are named `directory:<name>` and kept apart from the
//! local ones; local accounts always remain, at least one of them an admin.
//!
//! Single sign-on ([`oidc`], OpenID Connect) is off by default too. Its users
//! are named `oidc:<name>`, bound to the provider's subject, and kept apart
//! from local and directory users in the same way.
//!
//! SAML 2.0 single sign-on ([`saml`]) is off by default as well. Its users are
//! named `saml:<name>`, bound to the IdP's entity ID and their `NameID`, and
//! their sessions also end at the IdP's `SessionNotOnOrAfter`.

pub mod access;
pub mod directory;
pub mod oidc;
pub mod saml;
pub mod two_step;

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use ring::rand::SecureRandom as _;
use serde::{Deserialize, Serialize};

/// PBKDF2-HMAC-SHA256 rounds for new hashes (OWASP's figure for this PRF).
/// A stored hash with fewer is replaced when its user next signs in.
pub const ITERATIONS: u32 = 600_000;
const SALT_BYTES: usize = 16;
const HASH_BYTES: usize = 32;
pub const MIN_PASSWORD: usize = 8;
pub const MAX_USERS: usize = 50;
/// A session ends after this long without a request.
pub const SESSION_IDLE: Duration = Duration::from_secs(12 * 60 * 60);
/// Wrong passwords in a row before a name must wait.
const FAILURES: u32 = 5;
/// The first wait; each further wrong password doubles it, up to
/// [`MAX_LOCKOUT`].
const LOCKOUT: Duration = Duration::from_secs(30);
const MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// How a refused sign-in during a wait begins (the audit log tells a
/// lockout from a wrong password by it).
pub(crate) const LOCKED_OUT_PREFIX: &str = "too many wrong attempts";
/// Failures of names nobody has share one counter, so the table never holds
/// more than the users plus this.
const UNKNOWN_NAMES: &str = "";

/// How long a name that failed `count` times in a row must wait.
fn lockout_for(count: u32) -> Duration {
    if count < FAILURES {
        return Duration::ZERO;
    }
    let doublings = (count - FAILURES).min(10);
    LOCKOUT.saturating_mul(1 << doublings).min(MAX_LOCKOUT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordHash {
    pub salt: String,
    pub hash: String,
    pub iterations: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalUser {
    pub username: String,
    pub role: Role,
    /// Cameras this user may use; empty: every camera. Admins always have all.
    #[serde(default)]
    pub cameras: Vec<String>,
    pub password: PasswordHash,
    /// Two-step sign-in, when this user turned it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_step: Option<two_step::TwoStep>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub users: Vec<LocalUser>,
    /// Directory sign-in (LDAP, Active Directory); off by default.
    #[serde(
        default,
        skip_serializing_if = "directory::DirectoryConfig::is_default"
    )]
    pub directory: directory::DirectoryConfig,
    /// Directory users who signed in here (made at their first sign-in).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directory_users: Vec<directory::DirectoryUser>,
    /// Single sign-on (OpenID Connect); off by default.
    #[serde(default, skip_serializing_if = "oidc::OidcConfig::is_default")]
    pub oidc: oidc::OidcConfig,
    /// Single sign-on users who signed in here (made at their first sign-in).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oidc_users: Vec<oidc::OidcUser>,
    /// SAML 2.0 single sign-on; off by default.
    #[serde(default, skip_serializing_if = "saml::SamlConfig::is_default")]
    pub saml: saml::SamlConfig,
    /// SAML users who signed in here (made at their first sign-in).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saml_users: Vec<saml::SamlUser>,
}

/// Where a signed-in user's account is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A local account (`accounts.users`).
    #[default]
    Local,
    /// A directory account (`accounts.directory_users`).
    Directory,
    /// A single sign-on account (`accounts.oidc_users`).
    Oidc,
    /// A SAML single sign-on account (`accounts.saml_users`).
    Saml,
}

/// A user as clients see them: never the password hash, and of two-step
/// sign-in only whether it is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserView {
    pub username: String,
    pub role: Role,
    pub cameras: Vec<String>,
    pub two_step: bool,
}

impl From<&LocalUser> for UserView {
    fn from(user: &LocalUser) -> Self {
        Self {
            username: user.username.clone(),
            role: user.role,
            cameras: if user.role == Role::Admin {
                Vec::new()
            } else {
                user.cameras.clone()
            },
            two_step: user.two_step.is_some(),
        }
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes)
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> [u8; HASH_BYTES] {
    let mut out = [0u8; HASH_BYTES];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(iterations.max(1)).unwrap_or(NonZeroU32::MIN),
        salt,
        password.as_bytes(),
        &mut out,
    );
    out
}

pub fn random_bytes<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    ring::rand::SystemRandom::new().fill(&mut bytes).ok()?;
    Some(bytes)
}

impl PasswordHash {
    pub fn new(password: &str) -> Option<Self> {
        let salt: [u8; SALT_BYTES] = random_bytes()?;
        Some(Self {
            salt: b64(&salt),
            hash: b64(&derive(password, &salt, ITERATIONS)),
            iterations: ITERATIONS,
        })
    }

    /// Whether this hash has fewer rounds than new ones get.
    pub fn needs_upgrade(&self) -> bool {
        self.iterations < ITERATIONS
    }

    /// A hash of a password nobody knows, to check a name that does not
    /// exist against, so an unknown name costs the same time as a wrong
    /// password.
    fn decoy() -> &'static Self {
        static DECOY: std::sync::OnceLock<PasswordHash> = std::sync::OnceLock::new();
        DECOY.get_or_init(|| {
            let salt = [0x5a_u8; SALT_BYTES];
            Self {
                salt: b64(&salt),
                hash: b64(&derive("decoy-not-a-password", &salt, ITERATIONS)),
                iterations: ITERATIONS,
            }
        })
    }

    /// Constant-time check of `password` against the stored hash.
    pub fn verify(&self, password: &str) -> bool {
        let engine = base64::engine::general_purpose::STANDARD_NO_PAD;
        let (Ok(salt), Ok(hash)) = (engine.decode(&self.salt), engine.decode(&self.hash)) else {
            return false;
        };
        ring::pbkdf2::verify(
            ring::pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(self.iterations.max(1)).unwrap_or(NonZeroU32::MIN),
            &salt,
            password.as_bytes(),
            &hash,
        )
        .is_ok()
    }
}

pub fn valid_username(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn password_problem(password: &str) -> Option<String> {
    let length = password.chars().count();
    if length < MIN_PASSWORD {
        return Some(format!(
            "use a password of at least {MIN_PASSWORD} characters"
        ));
    }
    if length > 256 || password.chars().any(char::is_control) {
        return Some("the password is too long or has control characters".into());
    }
    None
}

impl AccountsConfig {
    pub fn user(&self, username: &str) -> Option<&LocalUser> {
        self.users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(username))
    }

    fn admins(&self) -> usize {
        self.users.iter().filter(|u| u.role == Role::Admin).count()
    }

    /// The directory user named `name` (`directory:…`).
    pub fn directory_user(&self, name: &str) -> Option<&directory::DirectoryUser> {
        self.directory_users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(name))
    }

    /// Whether directory users can sign in now: directory sign-in is on,
    /// and so is sign-in itself.
    pub fn directory_active(&self) -> bool {
        self.enabled && self.directory.enabled
    }

    /// The single sign-on user named `name` (`oidc:…`).
    pub fn oidc_user(&self, name: &str) -> Option<&oidc::OidcUser> {
        self.oidc_users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(name))
    }

    /// Whether single sign-on users can sign in now: single sign-on is on,
    /// and so is sign-in itself.
    pub fn oidc_active(&self) -> bool {
        self.enabled && self.oidc.enabled
    }

    /// The SAML user named `name` (`saml:…`).
    pub fn saml_user(&self, name: &str) -> Option<&saml::SamlUser> {
        self.saml_users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(name))
    }

    /// Whether SAML users can sign in now: SAML is on, and so is sign-in
    /// itself.
    pub fn saml_active(&self) -> bool {
        self.enabled && self.saml.enabled
    }

    /// The two-step sign-in of a local, directory or single sign-on user.
    pub fn two_step_of(&self, name: &str) -> Option<&two_step::TwoStep> {
        if directory::is_directory_name(name) {
            self.directory_user(name)?.two_step.as_ref()
        } else if oidc::is_oidc_name(name) {
            self.oidc_user(name)?.two_step.as_ref()
        } else if saml::is_saml_name(name) {
            self.saml_user(name)?.two_step.as_ref()
        } else {
            self.user(name)?.two_step.as_ref()
        }
    }

    /// Where a local, directory or single sign-on user's two-step sign-in is
    /// stored.
    pub fn two_step_slot(&mut self, name: &str) -> Option<&mut Option<two_step::TwoStep>> {
        if directory::is_directory_name(name) {
            self.directory_users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(name))
                .map(|u| &mut u.two_step)
        } else if oidc::is_oidc_name(name) {
            self.oidc_users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(name))
                .map(|u| &mut u.two_step)
        } else if saml::is_saml_name(name) {
            self.saml_users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(name))
                .map(|u| &mut u.two_step)
        } else {
            self.users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(name))
                .map(|u| &mut u.two_step)
        }
    }

    /// Why these accounts cannot be used, or `Ok`.
    pub fn validate(&self) -> Result<(), String> {
        if self.users.len() > MAX_USERS {
            return Err(format!("at most {MAX_USERS} users"));
        }
        let mut names = std::collections::HashSet::new();
        for user in &self.users {
            if !valid_username(&user.username) || !names.insert(user.username.to_ascii_lowercase())
            {
                return Err(format!(
                    "user name '{}' is invalid or taken (1–32 letters, digits, . _ -)",
                    user.username
                ));
            }
        }
        if self.enabled && self.admins() == 0 {
            return Err("sign-in needs at least one admin, or nobody could change settings".into());
        }
        // Break-glass: a local admin can sign in when the directory cannot.
        if self.directory.enabled && self.admins() == 0 {
            return Err(
                "directory sign-in needs at least one local admin account, so an admin \
                        can still sign in when the directory cannot be reached"
                    .into(),
            );
        }
        // The same for single sign-on: the provider may be unreachable too.
        if self.oidc.enabled && self.admins() == 0 {
            return Err(
                "single sign-on needs at least one local admin account, so an admin can \
                        still sign in when the sign-in provider cannot be reached"
                    .into(),
            );
        }
        // And for SAML.
        if self.saml.enabled && self.admins() == 0 {
            return Err(
                "SAML single sign-on needs at least one local admin account, so an admin can \
                        still sign in when the IdP cannot be reached"
                    .into(),
            );
        }
        self.directory.validate()?;
        self.oidc.validate()?;
        self.saml.validate()?;
        if self.saml_users.len() > saml::MAX_SAML_USERS {
            return Err(format!("at most {} SAML users", saml::MAX_SAML_USERS));
        }
        if let Some(bad) = self
            .saml_users
            .iter()
            .find(|u| !saml::is_saml_name(&u.username))
        {
            return Err(format!("'{}' is not a SAML user name", bad.username));
        }
        if self.oidc_users.len() > oidc::MAX_OIDC_USERS {
            return Err(format!(
                "at most {} single sign-on users",
                oidc::MAX_OIDC_USERS
            ));
        }
        if let Some(bad) = self
            .oidc_users
            .iter()
            .find(|u| !oidc::is_oidc_name(&u.username))
        {
            return Err(format!(
                "'{}' is not a single sign-on user name",
                bad.username
            ));
        }
        if self.directory_users.len() > directory::MAX_DIRECTORY_USERS {
            return Err(format!(
                "at most {} directory users",
                directory::MAX_DIRECTORY_USERS
            ));
        }
        if let Some(bad) = self
            .directory_users
            .iter()
            .find(|u| !directory::is_directory_name(&u.username))
        {
            return Err(format!("'{}' is not a directory user name", bad.username));
        }
        Ok(())
    }
}

/// A signed-in user, as the IPC gate sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// A local user's name, or `directory:<name>` for a directory user.
    pub username: String,
    pub role: Role,
    /// Empty: every camera.
    pub cameras: Vec<String>,
}

impl Session {
    /// Where the user's account is. Directory and single sign-on users'
    /// names have a `:`, which local names never have.
    pub fn source(&self) -> Source {
        source_of(&self.username)
    }

    pub fn of(user: &LocalUser) -> Self {
        let view = UserView::from(user);
        Self {
            username: view.username,
            role: view.role,
            cameras: view.cameras,
        }
    }

    pub fn of_oidc(user: &oidc::OidcUser) -> Self {
        Self {
            username: user.username.clone(),
            role: user.role,
            cameras: if user.role == Role::Admin {
                Vec::new()
            } else {
                user.cameras.clone()
            },
        }
    }

    pub fn of_saml(user: &saml::SamlUser) -> Self {
        Self {
            username: user.username.clone(),
            role: user.role,
            cameras: if user.role == Role::Admin {
                Vec::new()
            } else {
                user.cameras.clone()
            },
        }
    }

    pub fn of_directory(user: &directory::DirectoryUser) -> Self {
        Self {
            username: user.username.clone(),
            role: user.role,
            cameras: if user.role == Role::Admin {
                Vec::new()
            } else {
                user.cameras.clone()
            },
        }
    }

    pub fn sees(&self, camera_id: &str) -> bool {
        self.cameras.is_empty() || self.cameras.iter().any(|c| c == camera_id)
    }
}

/// Where a user named `name` keeps their account.
pub fn source_of(name: &str) -> Source {
    if directory::is_directory_name(name) {
        Source::Directory
    } else if oidc::is_oidc_name(name) {
        Source::Oidc
    } else if saml::is_saml_name(name) {
        Source::Saml
    } else {
        Source::Local
    }
}

struct Live {
    username: String,
    last_seen: Instant,
    /// When the session began (single sign-on users set up two-step sign-in
    /// only soon after signing in).
    started: Instant,
    source: Source,
    /// When the session ends whatever the requests (SAML: the IdP's
    /// `SessionNotOnOrAfter` or the longest session), and why.
    ends: Option<(Instant, &'static str)>,
}

/// When a directory user's sessions were last checked against the
/// directory, and last found still allowed ([`directory::recheck`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryCheck {
    pub checked: Instant,
    pub verified: Instant,
}

/// A right password of a two-step user, waiting for their code.
struct Pending {
    /// The user's name in lower case.
    user: String,
    /// A local user's password salt when the challenge was made (a changed
    /// password ends it); for a directory user, their sealed secret's nonce
    /// (a reset of their two-step sign-in ends it).
    password_salt: String,
    expires: Instant,
    wrong: u8,
    /// Codes for it being checked now (see [`Attempt::on_challenge`]).
    checking: u8,
    /// What the first step says in the audit log (its method and, for
    /// single sign-on, the provider's MFA); null for a local password. The
    /// first step writes no entry: the code step's entry has these.
    first_step: serde_json::Value,
}

/// A secret shown for enrolment, not yet confirmed with a code. Never used
/// for sign-in.
struct Enrol {
    secret: zeroize::Zeroizing<Vec<u8>>,
    expires: Instant,
}

/// How long the code step may take after the password.
pub const CHALLENGE_TTL: Duration = Duration::from_secs(5 * 60);
/// Wrong codes before a challenge ends and the password is needed again.
pub const CHALLENGE_TRIES: u8 = 3;
/// How long an enrolment's secret waits for its first code.
pub const ENROL_TTL: Duration = Duration::from_secs(10 * 60);

/// What a right password leads to.
pub enum Login {
    /// Signed in: a session token.
    Session(String, Session),
    /// The user (as configured) must also give a code.
    SecondStep(String),
}

/// The answer to a sign-in from a client that cannot ask for a code.
pub const SECOND_STEP_NEEDED: &str = "This account uses two-step sign-in. Update NeuroWatch to \
     sign in with a code from your authenticator app.";

/// Wrong passwords and codes of one name.
struct Failures {
    /// In a row.
    count: u32,
    /// When the last one was counted.
    at: Instant,
    /// Passwords or codes being checked now (see [`Sessions::attempt`]).
    checking: u32,
}

impl Failures {
    fn new() -> Self {
        Self {
            count: 0,
            at: Instant::now(),
            checking: 0,
        }
    }

    /// A name left alone for twice its longest wait starts again.
    fn forget_if_old(&mut self) {
        if self.at.elapsed() >= MAX_LOCKOUT * 2 {
            *self = Self {
                checking: self.checking,
                ..Self::new()
            };
        }
    }

    fn add(&mut self) {
        self.forget_if_old();
        self.count = self.count.saturating_add(1);
        self.at = Instant::now();
    }

    /// How long the name must still wait, if it is locked out.
    fn left(&self) -> Option<Duration> {
        lockout_for(self.count)
            .checked_sub(self.at.elapsed())
            .filter(|d| !d.is_zero())
    }
}

fn waiting(left: Duration) -> String {
    format!(
        "{LOCKED_OUT_PREFIX}; wait {} seconds and try again",
        left.as_secs().max(1)
    )
}

/// Sessions and sign-in throttling (in memory: a restart signs everyone out).
#[derive(Default)]
pub struct Sessions {
    live: Mutex<HashMap<String, Live>>,
    failures: Mutex<HashMap<String, Failures>>,
    pending: Mutex<HashMap<String, Pending>>,
    enrolling: Mutex<HashMap<String, Enrol>>,
    directory_checks: Mutex<HashMap<String, DirectoryCheck>>,
    /// Single sign-on users' re-checks and tokens (in memory only).
    oidc_checks: Mutex<HashMap<String, oidc::Check>>,
    /// When the session a SAML user is about to get must end (set at their
    /// IdP sign-in, used when it starts, perhaps after a two-step code).
    saml_ends: Mutex<HashMap<String, (Instant, Instant, &'static str)>>,
    /// SAML sessions that ended on time, for the audit log
    /// ([`saml::expiry`]).
    saml_ended: Mutex<Vec<(String, &'static str)>>,
}

/// Ended SAML sessions kept for the audit log at most.
const MAX_SAML_ENDED: usize = 1000;

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Sessions {
    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, Live>> {
        locked(&self.live)
    }

    /// The failure counter's key for `username`: a real user's own name, or
    /// one shared by every unknown name, so spraying names cannot grow the
    /// table.
    pub fn failure_key(accounts: &AccountsConfig, username: &str) -> String {
        match accounts.user(username) {
            Some(user) => user.username.to_ascii_lowercase(),
            None => UNKNOWN_NAMES.to_owned(),
        }
    }

    /// The failure counter's key for a directory sign-in as `typed`: the
    /// user's own when they signed in here before under that name, else one
    /// shared by every other directory name (so the table cannot grow).
    pub fn directory_failure_key(accounts: &AccountsConfig, typed: &str) -> String {
        let name = directory::qualified(typed);
        match accounts.directory_user(&name) {
            Some(user) => user.username.clone(),
            None => directory::PREFIX.to_owned(),
        }
    }

    /// `Err` with how long to wait while `key` is locked out after too many
    /// wrong passwords or codes (one counter for both).
    pub fn wait_for(&self, key: &str) -> Result<(), String> {
        match locked(&self.failures).get(key).and_then(Failures::left) {
            Some(left) => Err(waiting(left)),
            None => Ok(()),
        }
    }

    /// Count a wrong password or code against `key`.
    pub fn record_failure(&self, key: &str) {
        locked(&self.failures)
            .entry(key.to_owned())
            .or_insert_with(Failures::new)
            .add();
    }

    /// Start checking a password or code of `key`'s user. Until it is
    /// settled it counts as wrong, so tries sent at the same moment cannot
    /// get past the lockout: refused while `key` is locked out, or would be
    /// if the tries already being checked all turned out wrong.
    pub fn attempt(&self, key: &str) -> Result<Attempt<'_>, String> {
        let mut failures = locked(&self.failures);
        let entry = failures.entry(key.to_owned()).or_insert_with(Failures::new);
        entry.forget_if_old();
        let ahead = lockout_for(entry.count.saturating_add(entry.checking));
        if let Some(wait) = entry
            .left()
            .or_else(|| Some(ahead).filter(|d| entry.checking > 0 && !d.is_zero()))
        {
            return Err(waiting(wait));
        }
        entry.checking += 1;
        Ok(Attempt {
            sessions: self,
            key: key.to_owned(),
            challenge: None,
            settled: false,
        })
    }

    pub fn clear_failures(&self, key: &str) {
        let mut failures = locked(&self.failures);
        match failures.get_mut(key) {
            // Tries still being checked keep their place.
            Some(entry) if entry.checking > 0 => entry.count = 0,
            _ => {
                failures.remove(key);
            }
        }
    }

    /// A new session for `user`.
    pub fn start_session(&self, user: &LocalUser) -> Result<(String, Session), String> {
        let token = random_bytes::<32>()
            .map(|bytes| hex(&bytes))
            .ok_or("could not start a session")?;
        self.live().insert(
            token.clone(),
            Live {
                username: user.username.clone(),
                last_seen: Instant::now(),
                started: Instant::now(),
                source: Source::Local,
                ends: None,
            },
        );
        tracing::info!(username = %user.username, role = user.role.label(), "Signed in");
        Ok((token, Session::of(user)))
    }

    /// A new session for a directory user the directory just allowed.
    pub fn start_directory_session(
        &self,
        user: &directory::DirectoryUser,
    ) -> Result<(String, Session), String> {
        let token = random_bytes::<32>()
            .map(|bytes| hex(&bytes))
            .ok_or("could not start a session")?;
        let now = Instant::now();
        self.live().insert(
            token.clone(),
            Live {
                username: user.username.clone(),
                last_seen: now,
                started: now,
                source: Source::Directory,
                ends: None,
            },
        );
        self.directory_verified(&user.username, now);
        tracing::info!(username = %user.username, role = user.role.label(), "Signed in with the directory");
        Ok((token, Session::of_directory(user)))
    }

    /// The directory allowed `name` at `at` (a sign-in or a re-check).
    pub fn directory_verified(&self, name: &str, at: Instant) {
        locked(&self.directory_checks).insert(
            name.to_lowercase(),
            DirectoryCheck {
                checked: at,
                verified: at,
            },
        );
    }

    /// The directory could not be asked about `name` at `at`.
    pub fn directory_unchecked(&self, name: &str, at: Instant) {
        if let Some(check) = locked(&self.directory_checks).get_mut(&name.to_lowercase()) {
            check.checked = at;
        }
    }

    pub fn directory_check(&self, name: &str) -> Option<DirectoryCheck> {
        locked(&self.directory_checks)
            .get(&name.to_lowercase())
            .copied()
    }

    /// Directory users with a live session, once each.
    pub fn directory_signed_in(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .live()
            .values()
            .filter(|live| live.source == Source::Directory)
            .map(|live| live.username.to_lowercase())
            .collect();
        names.sort();
        names.dedup();
        // Forget checks of users no longer signed in.
        locked(&self.directory_checks).retain(|name, _| names.contains(name));
        names
    }

    /// End every directory user's session (directory sign-in turned off).
    pub fn end_directory_sessions(&self) {
        self.live()
            .retain(|_, live| live.source != Source::Directory);
        locked(&self.directory_checks).clear();
    }

    /// Keep `tokens` for single sign-on user `name`, who the provider just
    /// allowed at `at` (before their session starts: a two-step code may
    /// come first).
    pub fn oidc_signed_in_with(&self, name: &str, tokens: oidc::Tokens, at: Instant) {
        locked(&self.oidc_checks).insert(
            name.to_lowercase(),
            oidc::Check {
                checked: at,
                verified: at,
                tokens: Some(tokens),
                since: at,
            },
        );
    }

    /// A new session for a single sign-on user the provider just allowed
    /// (their tokens kept by [`Self::oidc_signed_in_with`]).
    pub fn start_oidc_session(&self, user: &oidc::OidcUser) -> Result<(String, Session), String> {
        let token = random_bytes::<32>()
            .map(|bytes| hex(&bytes))
            .ok_or("could not start a session")?;
        let now = Instant::now();
        self.live().insert(
            token.clone(),
            Live {
                username: user.username.clone(),
                last_seen: now,
                started: now,
                source: Source::Oidc,
                ends: None,
            },
        );
        let mut checks = locked(&self.oidc_checks);
        let check = checks
            .entry(user.username.to_lowercase())
            .or_insert_with(|| oidc::Check {
                checked: now,
                verified: now,
                tokens: None,
                since: now,
            });
        check.checked = now;
        check.verified = now;
        drop(checks);
        tracing::info!(username = %user.username, role = user.role.label(), "Signed in with single sign-on");
        Ok((token, Session::of_oidc(user)))
    }

    /// The provider confirmed `name` at `at`; `tokens` replace the kept ones
    /// when given (a refresh).
    pub fn oidc_verified(&self, name: &str, at: Instant, tokens: Option<oidc::Tokens>) {
        if let Some(check) = locked(&self.oidc_checks).get_mut(&name.to_lowercase()) {
            check.checked = at;
            check.verified = at;
            if tokens.is_some() {
                check.tokens = tokens;
            }
        }
    }

    /// The provider could not be asked about `name` at `at`.
    pub fn oidc_unchecked(&self, name: &str, at: Instant) {
        if let Some(check) = locked(&self.oidc_checks).get_mut(&name.to_lowercase()) {
            check.checked = at;
        }
    }

    pub fn oidc_check(&self, name: &str) -> Option<oidc::Check> {
        locked(&self.oidc_checks).get(&name.to_lowercase()).cloned()
    }

    /// Single sign-on users with a live session, once each. Kept tokens of
    /// users without one are forgotten (after a two-step code's time).
    pub fn oidc_signed_in(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .live()
            .values()
            .filter(|live| live.source == Source::Oidc)
            .map(|live| live.username.to_lowercase())
            .collect();
        names.sort();
        names.dedup();
        locked(&self.oidc_checks)
            .retain(|name, check| names.contains(name) || check.since.elapsed() < CHALLENGE_TTL);
        names
    }

    /// End every single sign-on session (single sign-on turned off), and
    /// forget their tokens.
    pub fn end_oidc_sessions(&self) {
        self.live().retain(|_, live| live.source != Source::Oidc);
        locked(&self.oidc_checks).clear();
    }

    /// The SAML user `name` signed in with the IdP at `at`: the session
    /// they get next ends after `lasts` (for `reason`).
    pub fn saml_signed_in_until(&self, name: &str, lasts: Duration, reason: &'static str) {
        let now = Instant::now();
        let mut ends = locked(&self.saml_ends);
        ends.retain(|_, (_, since, _)| since.elapsed() < CHALLENGE_TTL);
        ends.insert(name.to_lowercase(), (now + lasts, now, reason));
    }

    /// A new session for a SAML user the IdP just allowed, ending when
    /// [`Self::saml_signed_in_until`] said (or after the default longest
    /// session).
    pub fn start_saml_session(&self, user: &saml::SamlUser) -> Result<(String, Session), String> {
        let token = random_bytes::<32>()
            .map(|bytes| hex(&bytes))
            .ok_or("could not start a session")?;
        let now = Instant::now();
        let ends = locked(&self.saml_ends)
            .remove(&user.username.to_lowercase())
            .map(|(end, _, reason)| (end, reason))
            .unwrap_or((
                now + Duration::from_secs(saml::DEFAULT_MAX_SESSION_SECS),
                "max_session",
            ));
        if ends.0 <= now {
            return Err("the IdP's session has already ended; sign in again".into());
        }
        self.live().insert(
            token.clone(),
            Live {
                username: user.username.clone(),
                last_seen: now,
                started: now,
                source: Source::Saml,
                ends: Some(ends),
            },
        );
        tracing::info!(username = %user.username, role = user.role.label(), "Signed in with SAML");
        Ok((token, Session::of_saml(user)))
    }

    /// SAML users with a live session, once each.
    pub fn saml_signed_in(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .live()
            .values()
            .filter(|live| live.source == Source::Saml)
            .map(|live| live.username.to_lowercase())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// End every SAML session (SAML turned off, or another IdP): the names
    /// signed out.
    pub fn end_saml_sessions(&self) -> Vec<String> {
        let mut ended = Vec::new();
        self.live().retain(|_, live| {
            if live.source == Source::Saml {
                ended.push(live.username.clone());
                false
            } else {
                true
            }
        });
        locked(&self.saml_ends).clear();
        ended.sort();
        ended.dedup();
        ended
    }

    /// SAML sessions that reached their end (removed now), with why.
    pub fn take_saml_ended(&self) -> Vec<(String, &'static str)> {
        let now = Instant::now();
        let mut ended = std::mem::take(&mut *locked(&self.saml_ended));
        self.live().retain(|_, live| match live.ends {
            Some((end, reason)) if end <= now => {
                ended.push((live.username.clone(), reason));
                false
            }
            _ => true,
        });
        ended
    }

    /// Bring every SAML session's end `by` closer (tests).
    #[cfg(test)]
    pub fn age_saml_ends_for_test(&self, by: Duration) {
        for live in self.live().values_mut() {
            if let Some((end, reason)) = live.ends {
                live.ends = Some((end.checked_sub(by).unwrap_or(end), reason));
            }
        }
    }

    /// When the session behind `token` ends whatever the requests (tests).
    #[cfg(test)]
    pub fn session_ends_in(&self, token: &str) -> Option<Duration> {
        self.live()
            .get(token)
            .and_then(|live| live.ends)
            .map(|(end, _)| end.saturating_duration_since(Instant::now()))
    }

    /// How long ago the session behind `token` began, if it is current.
    pub fn session_age(&self, token: &str) -> Option<Duration> {
        self.live().get(token).map(|live| live.started.elapsed())
    }

    /// Make every kept single sign-on check `by` older (tests).
    #[cfg(test)]
    pub fn age_oidc_checks_for_test(&self, by: Duration) {
        let back = |at: Instant| at.checked_sub(by).unwrap_or(at);
        for check in locked(&self.oidc_checks).values_mut() {
            check.checked = back(check.checked);
            check.verified = back(check.verified);
            check.since = back(check.since);
        }
    }

    /// Make every session `by` older (tests).
    #[cfg(test)]
    pub fn age_sessions_for_test(&self, by: Duration) {
        for live in self.live().values_mut() {
            live.started = live.started.checked_sub(by).unwrap_or(live.started);
        }
    }

    /// Sign in a user without two-step sign-in; a new session token, or why
    /// not. A two-step user gets [`SECOND_STEP_NEEDED`] (see
    /// [`Self::check_password`]).
    pub fn login(
        &self,
        accounts: &AccountsConfig,
        username: &str,
        password: &str,
    ) -> Result<(String, Session), String> {
        match self.check_password(accounts, username, password)? {
            Login::Session(token, session) => Ok((token, session)),
            Login::SecondStep(_) => Err(SECOND_STEP_NEEDED.into()),
        }
    }

    /// Check a password: a session for a user without two-step sign-in; for
    /// a two-step user only [`Login::SecondStep`]. Their failures are not
    /// cleared until the code step passes, so knowing the password cannot
    /// reset the count between rounds of guessed codes.
    pub fn check_password(
        &self,
        accounts: &AccountsConfig,
        username: &str,
        password: &str,
    ) -> Result<Login, String> {
        let known = accounts.user(username);
        let key = Self::failure_key(accounts, username);
        self.wait_for(&key)?;
        // Unknown names are checked against a decoy, so the time taken does
        // not tell a missing name from a wrong password.
        let user = match known {
            Some(user) => user.password.verify(password).then_some(user),
            None => {
                let _ = PasswordHash::decoy().verify(password);
                None
            }
        };
        let Some(user) = user else {
            self.record_failure(&key);
            tracing::warn!(username, "Wrong user name or password");
            return Err("wrong user name or password".into());
        };
        if user.two_step.is_some() {
            return Ok(Login::SecondStep(user.username.clone()));
        }
        self.clear_failures(&key);
        let (token, session) = self.start_session(user)?;
        Ok(Login::Session(token, session))
    }

    /// A new code-step challenge for `user`, replacing any earlier one of
    /// theirs (one per user, so the table holds at most [`MAX_USERS`]).
    pub fn start_challenge(&self, user: &LocalUser) -> Option<String> {
        self.challenge_for(
            &user.username,
            user.password.salt.clone(),
            serde_json::Value::Null,
        )
    }

    /// A code-step challenge for a directory user with two-step sign-in;
    /// `first_step`: the directory sign-in's audit details.
    pub fn start_directory_challenge(
        &self,
        user: &directory::DirectoryUser,
        first_step: serde_json::Value,
    ) -> Option<String> {
        let binding = user.two_step.as_ref()?.secret.nonce.clone();
        self.challenge_for(&user.username, binding, first_step)
    }

    /// A code-step challenge for a single sign-on user with two-step
    /// sign-in (after the provider's sign-in, whose audit details are
    /// `first_step`).
    pub fn start_oidc_challenge(
        &self,
        user: &oidc::OidcUser,
        first_step: serde_json::Value,
    ) -> Option<String> {
        let binding = user.two_step.as_ref()?.secret.nonce.clone();
        self.challenge_for(&user.username, binding, first_step)
    }

    /// A code-step challenge for a SAML user with two-step sign-in (after
    /// the IdP's sign-in, whose audit details are `first_step`).
    pub fn start_saml_challenge(
        &self,
        user: &saml::SamlUser,
        first_step: serde_json::Value,
    ) -> Option<String> {
        let binding = user.two_step.as_ref()?.secret.nonce.clone();
        self.challenge_for(&user.username, binding, first_step)
    }

    fn challenge_for(
        &self,
        username: &str,
        binding: String,
        first_step: serde_json::Value,
    ) -> Option<String> {
        let challenge = hex(&random_bytes::<32>()?);
        let name = username.to_lowercase();
        let mut pending = locked(&self.pending);
        let now = Instant::now();
        pending.retain(|_, p| p.expires > now && p.user != name);
        pending.insert(
            challenge.clone(),
            Pending {
                user: name,
                password_salt: binding,
                expires: now + CHALLENGE_TTL,
                wrong: 0,
                checking: 0,
                first_step,
            },
        );
        Some(challenge)
    }

    /// For the audit log: whom `challenge` was made for (name in lower case)
    /// and its first step's details, while it is in the table, current or
    /// not. Read before a code is checked, since a wrong one can end it.
    /// Changes nothing.
    pub fn challenge_audit(&self, challenge: &str) -> Option<(String, serde_json::Value)> {
        locked(&self.pending)
            .get(challenge)
            .map(|p| (p.user.clone(), p.first_step.clone()))
    }

    /// The user (as configured) a challenge is for, if it is still current:
    /// not expired or used, and the user still has two-step sign-in and the
    /// same password.
    pub fn challenge_user(&self, accounts: &AccountsConfig, challenge: &str) -> Option<String> {
        let mut pending = locked(&self.pending);
        let entry = pending.get(challenge)?;
        let user = if directory::is_directory_name(&entry.user) {
            // Only while directory sign-in is on, for the same enrolment.
            accounts
                .directory_user(&entry.user)
                .filter(|_| accounts.directory_active())
                .filter(|u| {
                    u.two_step
                        .as_ref()
                        .is_some_and(|t| t.secret.nonce == entry.password_salt)
                })
                .map(|u| u.username.clone())
        } else if oidc::is_oidc_name(&entry.user) {
            // Only while single sign-on is on, for the same enrolment.
            accounts
                .oidc_user(&entry.user)
                .filter(|_| accounts.oidc_active())
                .filter(|u| {
                    u.two_step
                        .as_ref()
                        .is_some_and(|t| t.secret.nonce == entry.password_salt)
                })
                .map(|u| u.username.clone())
        } else if saml::is_saml_name(&entry.user) {
            // Only while SAML is on, for the same enrolment.
            accounts
                .saml_user(&entry.user)
                .filter(|_| accounts.saml_active())
                .filter(|u| {
                    u.two_step
                        .as_ref()
                        .is_some_and(|t| t.secret.nonce == entry.password_salt)
                })
                .map(|u| u.username.clone())
        } else {
            accounts
                .user(&entry.user)
                .filter(|u| u.two_step.is_some() && u.password.salt == entry.password_salt)
                .map(|u| u.username.clone())
        };
        match user {
            Some(user) if entry.expires > Instant::now() => Some(user),
            _ => {
                pending.remove(challenge);
                None
            }
        }
    }

    /// Use up a challenge; false if it was already used or ended.
    pub fn finish_challenge(&self, challenge: &str) -> bool {
        locked(&self.pending).remove(challenge).is_some()
    }

    /// Hold a secret shown for enrolment until its first code confirms it.
    pub fn begin_enrolment(&self, username: &str, secret: zeroize::Zeroizing<Vec<u8>>) {
        let now = Instant::now();
        let mut enrolling = locked(&self.enrolling);
        enrolling.retain(|_, e| e.expires > now);
        enrolling.insert(
            username.to_lowercase(),
            Enrol {
                secret,
                expires: now + ENROL_TTL,
            },
        );
    }

    /// The secret waiting for `username`'s confirmation, if not expired.
    pub fn enrolment(&self, username: &str) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        let name = username.to_lowercase();
        let mut enrolling = locked(&self.enrolling);
        match enrolling.get(&name) {
            Some(enrol) if enrol.expires > Instant::now() => Some(enrol.secret.clone()),
            Some(_) => {
                enrolling.remove(&name);
                None
            }
            None => None,
        }
    }

    /// Forget `username`'s code challenges and unconfirmed enrolment.
    pub fn end_two_step(&self, username: &str) {
        let name = username.to_lowercase();
        locked(&self.pending).retain(|_, p| p.user != name);
        locked(&self.enrolling).remove(&name);
    }

    /// The session behind `token`, if it is current (its user as configured now).
    pub fn session(&self, accounts: &AccountsConfig, token: &str) -> Option<Session> {
        let mut live = self.live();
        let entry = live.get_mut(token)?;
        if entry.last_seen.elapsed() > SESSION_IDLE {
            live.remove(token);
            return None;
        }
        // Past its end (a SAML session): refused, and kept for the audit log.
        if let Some((end, reason)) = entry.ends {
            if end <= Instant::now() {
                let username = entry.username.clone();
                live.remove(token);
                drop(live);
                let mut ended = locked(&self.saml_ended);
                if ended.len() < MAX_SAML_ENDED {
                    ended.push((username, reason));
                }
                return None;
            }
        }
        let session = match entry.source {
            Source::Local => accounts.user(&entry.username).map(Session::of),
            // Only while directory sign-in is on, and as last read from the
            // directory (re-checks keep the record current).
            Source::Directory => accounts
                .directory_user(&entry.username)
                .filter(|_| accounts.directory_active())
                .map(Session::of_directory),
            // Only while single sign-on is on, as last read from the
            // provider.
            Source::Oidc => accounts
                .oidc_user(&entry.username)
                .filter(|_| accounts.oidc_active())
                .map(Session::of_oidc),
            // Only while SAML is on, as last read from the IdP.
            Source::Saml => accounts
                .saml_user(&entry.username)
                .filter(|_| accounts.saml_active())
                .map(Session::of_saml),
        };
        let Some(session) = session else {
            live.remove(token);
            return None;
        };
        entry.last_seen = Instant::now();
        Some(session)
    }

    pub fn logout(&self, token: &str) {
        self.live().remove(token);
    }

    /// End every session of `username` (removed, or its password changed),
    /// and any code challenge or enrolment of theirs.
    pub fn end_user(&self, username: &str) {
        self.live()
            .retain(|_, live| !live.username.eq_ignore_ascii_case(username));
        self.end_two_step(username);
        locked(&self.directory_checks).remove(&username.to_lowercase());
        locked(&self.oidc_checks).remove(&username.to_lowercase());
        locked(&self.saml_ends).remove(&username.to_lowercase());
    }

    /// Make every pending challenge and enrolment out of date.
    #[cfg(test)]
    pub fn expire_pending_for_test(&self) {
        let now = Instant::now();
        for p in locked(&self.pending).values_mut() {
            p.expires = now;
        }
        for e in locked(&self.enrolling).values_mut() {
            e.expires = now;
        }
    }
}

/// A password or code being checked (see [`Sessions::attempt`]). Dropped
/// without [`Attempt::failed`] it counts for nothing: it was right, or could
/// not be checked.
#[must_use]
pub struct Attempt<'a> {
    sessions: &'a Sessions,
    key: String,
    challenge: Option<String>,
    settled: bool,
}

impl Attempt<'_> {
    /// Also take one of `challenge`'s tries; `None` when it has ended or the
    /// tries it has left are all being checked.
    pub fn on_challenge(mut self, challenge: &str) -> Option<Self> {
        let sessions = self.sessions;
        let mut pending = locked(&sessions.pending);
        let entry = pending.get_mut(challenge)?;
        if entry.wrong.saturating_add(entry.checking) >= CHALLENGE_TRIES {
            return None;
        }
        entry.checking += 1;
        drop(pending);
        self.challenge = Some(challenge.to_owned());
        Some(self)
    }

    /// It was wrong: count it against the name and the challenge. True when
    /// the challenge has now ended.
    pub fn failed(mut self) -> bool {
        self.settle(true)
    }

    fn settle(&mut self, wrong: bool) -> bool {
        if std::mem::replace(&mut self.settled, true) {
            return false;
        }
        {
            let mut failures = locked(&self.sessions.failures);
            let entry = failures
                .entry(self.key.clone())
                .or_insert_with(Failures::new);
            entry.checking = entry.checking.saturating_sub(1);
            if wrong {
                entry.add();
            }
            if entry.count == 0 && entry.checking == 0 {
                failures.remove(&self.key);
            }
        }
        let Some(challenge) = &self.challenge else {
            return false;
        };
        let mut pending = locked(&self.sessions.pending);
        let Some(entry) = pending.get_mut(challenge) else {
            return true;
        };
        entry.checking = entry.checking.saturating_sub(1);
        if wrong {
            entry.wrong = entry.wrong.saturating_add(1);
            if entry.wrong >= CHALLENGE_TRIES {
                pending.remove(challenge);
                return true;
            }
        }
        false
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.settle(false);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str, role: Role, password: &str) -> LocalUser {
        LocalUser {
            username: name.into(),
            role,
            cameras: vec!["cam-1".into()],
            password: PasswordHash::new(password).unwrap(),
            two_step: None,
        }
    }

    #[test]
    fn passwords_are_salted_hashes_that_verify_only_the_right_password() {
        let a = PasswordHash::new("correct horse").unwrap();
        let b = PasswordHash::new("correct horse").unwrap();
        assert_ne!(a.hash, b.hash, "a random salt per password");
        assert!(a.verify("correct horse"));
        assert!(!a.verify("correct horsE") && !a.verify(""));
        assert!(!a.hash.contains("horse"));
        assert_eq!(
            password_problem("short"),
            Some("use a password of at least 8 characters".into())
        );
        assert_eq!(password_problem("long enough"), None);
    }

    #[test]
    fn accounts_need_unique_names_and_an_admin_once_turned_on() {
        let mut accounts = AccountsConfig {
            enabled: true,
            users: vec![user("ana", Role::Viewer, "password1")],
            ..Default::default()
        };
        assert!(accounts.validate().is_err(), "no admin");
        accounts.users.push(user("Boss", Role::Admin, "password2"));
        assert!(accounts.validate().is_ok());
        accounts.users.push(user("boss", Role::Viewer, "password3"));
        assert!(accounts.validate().is_err(), "names are case-insensitive");
        accounts.users.pop();
        accounts
            .users
            .push(user("bad name!", Role::Viewer, "password3"));
        assert!(accounts.validate().is_err());
    }

    #[test]
    fn sign_in_gives_a_session_slows_guessing_and_follows_the_user() {
        let mut accounts = AccountsConfig {
            enabled: true,
            users: vec![
                user("ana", Role::Operator, "password1"),
                user("root", Role::Admin, "password2"),
            ],
            ..Default::default()
        };
        let sessions = Sessions::default();
        let (token, session) = sessions.login(&accounts, "ANA", "password1").unwrap();
        assert_eq!(
            (session.role, session.cameras.clone()),
            (Role::Operator, vec!["cam-1".to_owned()])
        );
        assert!(session.sees("cam-1") && !session.sees("cam-2"));
        assert_eq!(sessions.session(&accounts, &token), Some(session));
        assert!(sessions.session(&accounts, "forged").is_none());
        let (admin_token, admin) = sessions.login(&accounts, "root", "password2").unwrap();
        assert!(admin.cameras.is_empty(), "admins see every camera");
        // Guessing: five wrong passwords lock the name for a while.
        for _ in 0..5 {
            assert!(sessions.login(&accounts, "root", "nope").is_err());
        }
        assert!(sessions
            .login(&accounts, "root", "password2")
            .unwrap_err()
            .contains("wait"));
        // A changed role applies to live sessions; a removed user loses them.
        accounts.users[0].role = Role::Viewer;
        assert_eq!(
            sessions.session(&accounts, &token).unwrap().role,
            Role::Viewer
        );
        accounts.users.remove(0);
        assert!(sessions.session(&accounts, &token).is_none());
        sessions.end_user("ROOT");
        assert!(sessions.session(&accounts, &admin_token).is_none());
    }

    #[test]
    fn the_wait_grows_with_each_wrong_password_up_to_a_limit() {
        assert_eq!(lockout_for(4), Duration::ZERO);
        assert_eq!(lockout_for(5), Duration::from_secs(30));
        assert_eq!(lockout_for(6), Duration::from_secs(60));
        assert_eq!(lockout_for(7), Duration::from_secs(120));
        assert_eq!(lockout_for(1_000_000), MAX_LOCKOUT);
    }

    #[test]
    fn names_nobody_has_cannot_grow_the_failure_table_and_cost_a_hash() {
        let accounts = AccountsConfig {
            enabled: true,
            users: vec![user("ana", Role::Operator, "password1")],
            ..Default::default()
        };
        let sessions = Sessions::default();
        let started = Instant::now();
        let _ = sessions.login(&accounts, "nobody", "whatever1");
        let unknown = started.elapsed();
        let started = Instant::now();
        let _ = sessions.login(&accounts, "ana", "whatever1");
        let wrong = started.elapsed();
        assert!(
            unknown * 4 > wrong,
            "an unknown name ran no hash: {unknown:?} against {wrong:?}"
        );
        for n in 0..20 {
            let _ = sessions.login(&accounts, &format!("ghost{n}"), "whatever1");
        }
        let table = sessions.failures.lock().unwrap().len();
        assert!(table <= 2, "table holds {table} names");
    }

    #[test]
    fn old_hashes_are_marked_for_an_upgrade_and_still_verify() {
        let salt = [7_u8; SALT_BYTES];
        let old = PasswordHash {
            salt: b64(&salt),
            hash: b64(&derive("password-old", &salt, 210_000)),
            iterations: 210_000,
        };
        assert!(old.verify("password-old") && old.needs_upgrade());
        let fresh = PasswordHash::new("password-new").unwrap();
        assert_eq!(fresh.iterations, 600_000);
        assert!(!fresh.needs_upgrade());
    }

    fn with_two_step(mut user: LocalUser) -> LocalUser {
        user.two_step = Some(two_step::TwoStep {
            secret: two_step::SealedSecret {
                v: 1,
                key_id: "00".into(),
                nonce: String::new(),
                data: String::new(),
            },
            last_step: 0,
            recovery: Vec::new(),
        });
        user
    }

    #[test]
    fn wrong_codes_share_the_password_lockout() {
        let accounts = AccountsConfig {
            enabled: true,
            users: vec![with_two_step(user("ana", Role::Admin, "password1"))],
            ..Default::default()
        };
        let sessions = Sessions::default();
        for _ in 0..3 {
            assert!(sessions.login(&accounts, "ana", "nope").is_err());
        }
        // Two wrong codes make five failures on the same name.
        sessions.record_failure("ana");
        sessions.record_failure("ana");
        let waiting = sessions.wait_for("ana").unwrap_err();
        assert!(
            waiting.starts_with("too many wrong attempts; wait"),
            "{waiting}"
        );
        // Signing in says so in words that fit wrong codes too.
        assert!(sessions
            .check_password(&accounts, "ana", "password1")
            .err()
            .unwrap()
            .starts_with("too many wrong attempts; wait"));
        // The doubling goes on from there.
        sessions.record_failure("ana");
        assert_eq!(
            locked(&sessions.failures).get("ana").map(|f| f.count),
            Some(6)
        );
        assert_eq!(lockout_for(6), Duration::from_secs(60));
    }

    #[test]
    fn a_right_password_alone_does_not_clear_failures_for_a_two_step_user() {
        let accounts = AccountsConfig {
            enabled: true,
            users: vec![
                with_two_step(user("ana", Role::Admin, "password1")),
                user("bob", Role::Viewer, "password2"),
            ],
            ..Default::default()
        };
        let sessions = Sessions::default();
        assert!(sessions.login(&accounts, "ana", "nope").is_err());
        let Ok(Login::SecondStep(name)) = sessions.check_password(&accounts, "ANA", "password1")
        else {
            panic!("a two-step user needs a code");
        };
        assert_eq!(name, "ana");
        assert_eq!(
            locked(&sessions.failures).get("ana").map(|f| f.count),
            Some(1)
        );
        assert!(
            sessions.live().is_empty(),
            "no session from the password alone"
        );
        assert_eq!(
            sessions.login(&accounts, "ana", "password1").unwrap_err(),
            SECOND_STEP_NEEDED
        );
        // Without two-step sign-in a right password still clears them.
        assert!(sessions.login(&accounts, "bob", "nope").is_err());
        assert!(sessions.login(&accounts, "bob", "password2").is_ok());
        assert!(!locked(&sessions.failures).contains_key("bob"));
    }

    #[test]
    fn tries_being_checked_count_toward_the_lockout() {
        let sessions = Sessions::default();
        let checking = |key: &str| locked(&sessions.failures).get(key).map(|f| f.checking);
        // Five at once from a clean name: a sixth must wait.
        let five: Vec<_> = (0..5).map(|_| sessions.attempt("ana").unwrap()).collect();
        let refused = sessions.attempt("ana").err().unwrap();
        assert!(
            refused.starts_with("too many wrong attempts; wait 30 seconds"),
            "{refused}"
        );
        // Right, or not checked at all: they count for nothing.
        drop(five);
        assert!(!locked(&sessions.failures).contains_key("ana"));
        // With four wrong already, one more at a time.
        for _ in 0..4 {
            sessions.record_failure("ana");
        }
        let last = sessions.attempt("ana").unwrap();
        assert!(sessions.attempt("ana").is_err());
        assert_eq!(checking("ana"), Some(1), "the refused one let go");
        assert!(!last.failed(), "no challenge to end");
        assert_eq!(
            locked(&sessions.failures).get("ana").map(|f| f.count),
            Some(5)
        );
        assert!(sessions.wait_for("ana").is_err() && sessions.attempt("ana").is_err());
        // A right code clears the count; tries still being checked keep
        // their place and count if wrong.
        let (a, b) = (
            sessions.attempt("bob").unwrap(),
            sessions.attempt("bob").unwrap(),
        );
        sessions.record_failure("bob");
        sessions.clear_failures("bob");
        assert_eq!(checking("bob"), Some(2));
        b.failed();
        drop(a);
        assert_eq!(
            locked(&sessions.failures)
                .get("bob")
                .map(|f| (f.count, f.checking)),
            Some((1, 0))
        );
    }

    #[test]
    fn a_challenge_takes_at_most_three_codes_at_once() {
        let accounts = AccountsConfig {
            enabled: true,
            users: vec![with_two_step(user("ana", Role::Admin, "password1"))],
            ..Default::default()
        };
        let sessions = Sessions::default();
        let challenge = sessions.start_challenge(&accounts.users[0]).unwrap();
        let take = || sessions.attempt("ana").unwrap().on_challenge(&challenge);
        let mut three: Vec<_> = (0..3).map(|_| take().unwrap()).collect();
        assert!(take().is_none(), "its tries are all being checked");
        assert_eq!(
            locked(&sessions.failures).get("ana").map(|f| f.checking),
            Some(3)
        );
        // One could not be checked: its try is free again.
        drop(three.pop());
        let again = take().unwrap();
        assert!(!three.pop().unwrap().failed() && !three.pop().unwrap().failed());
        assert!(again.failed(), "the third wrong code ends it");
        assert!(sessions.challenge_user(&accounts, &challenge).is_none());
        assert!(take().is_none());
        assert_eq!(
            locked(&sessions.failures)
                .get("ana")
                .map(|f| (f.count, f.checking)),
            Some((3, 0))
        );
    }

    #[test]
    fn challenges_are_one_per_user_single_use_and_end_with_the_user() {
        let mut accounts = AccountsConfig {
            enabled: true,
            users: vec![with_two_step(user("ana", Role::Admin, "password1"))],
            ..Default::default()
        };
        let sessions = Sessions::default();
        let first = sessions.start_challenge(&accounts.users[0]).unwrap();
        let second = sessions.start_challenge(&accounts.users[0]).unwrap();
        assert_eq!(first.len(), 64);
        assert!(
            sessions.challenge_user(&accounts, &first).is_none(),
            "replaced"
        );
        assert_eq!(
            sessions.challenge_user(&accounts, &second).as_deref(),
            Some("ana")
        );
        let wrong = || {
            sessions
                .attempt("ana")
                .unwrap()
                .on_challenge(&second)
                .unwrap()
                .failed()
        };
        assert!(!wrong() && !wrong());
        assert!(wrong(), "the third wrong code ends it");
        assert!(sessions.challenge_user(&accounts, &second).is_none());
        let third = sessions.start_challenge(&accounts.users[0]).unwrap();
        assert!(sessions.finish_challenge(&third));
        assert!(!sessions.finish_challenge(&third), "single use");
        // A changed password ends a challenge; so does the user's sign-out.
        let fourth = sessions.start_challenge(&accounts.users[0]).unwrap();
        accounts.users[0].password = PasswordHash::new("password9").unwrap();
        assert!(sessions.challenge_user(&accounts, &fourth).is_none());
        let fifth = sessions.start_challenge(&accounts.users[0]).unwrap();
        sessions.end_user("ANA");
        assert!(sessions.challenge_user(&accounts, &fifth).is_none());
        let sixth = sessions.start_challenge(&accounts.users[0]).unwrap();
        sessions.expire_pending_for_test();
        assert!(
            sessions.challenge_user(&accounts, &sixth).is_none(),
            "expired"
        );
    }
}
