//! Directory sign-in: LDAP and Active Directory accounts on this recorder.
//!
//! Off by default (`accounts.directory.enabled`), and used only while local
//! sign-in is required (`accounts.enabled`). With it on, people sign in with
//! their directory name and password; nothing about them is set up here
//! beforehand.
//!
//! - **Who may sign in, as what.** An ordered list of group → role mappings
//!   ([`GroupMapping`]). Of every group the user is in that a mapping names,
//!   the highest role wins (admin > operator > viewer); the mappings with
//!   that role give the cameras: all cameras if any of them has none listed,
//!   else every camera any of them lists. Admins always have every camera.
//!   No mapped group: the sign-in is refused like a wrong password.
//! - **Created on first sign-in.** A directory user gets a small record in
//!   `accounts.directory_users` ([`DirectoryUser`]): their role and cameras
//!   as last read from the directory, and their own two-step sign-in, if they
//!   turn it on. Role and cameras are read again at every sign-in and at
//!   every re-check ([`recheck`]). Their directory password is never stored,
//!   logged or returned.
//! - **Separate from local accounts.** A directory user is named
//!   `directory:<their directory name>` everywhere on this recorder
//!   (sessions, the audit log, two-step sign-in). A local user name cannot
//!   contain `:`, so a directory account never matches, shadows or changes a
//!   local account, and local accounts keep working when the directory cannot
//!   be reached. At least one local admin must exist while directory sign-in
//!   is on.
//! - **Two-step sign-in.** With "Trust the directory's own MFA" off (the
//!   default), a directory user may turn on NeuroWatch's own two-step
//!   sign-in, and must then give a code after their password, as a local
//!   user does. With it on, NeuroWatch asks no code of directory users and
//!   they cannot turn it on here (their directory handles it).
//! - **Re-checks.** Signed-in directory users are looked up again with the
//!   service account every [`DirectoryConfig::recheck_interval_secs`]
//!   (default 15 minutes): see [`recheck`].
//!
//! The LDAP work is behind [`DirectoryClient`]: [`ldap::LdapDirectory`]
//! speaks to a real server; tests use their own.

pub mod ber;
pub mod filter;
pub mod ldap;
pub mod recheck;
pub mod secret;
pub mod tls;

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::two_step::{SealedSecret, TwoStep};
use super::Role;

/// What a directory user's name starts with on this recorder.
pub const PREFIX: &str = "directory:";
/// Re-checks of signed-in directory users: every 15 minutes by default.
pub const DEFAULT_RECHECK_SECS: u64 = 15 * 60;
pub const MIN_RECHECK_SECS: u64 = 60;
pub const MAX_RECHECK_SECS: u64 = 24 * 60 * 60;
/// Re-checks in a row that may fail to reach the directory before the
/// sessions they could not check end (see [`recheck`]).
pub const UNREACHABLE_CHECKS: u32 = 3;
pub const MAX_MAPPINGS: usize = 100;
/// Directory users with a record on this recorder.
pub const MAX_DIRECTORY_USERS: usize = 1000;
/// Longest name typed at sign-in, in characters.
pub const MAX_TYPED_NAME: usize = 256;
const MAX_TEXT: usize = 1024;

/// A directory group and the role (and cameras) its members get.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMapping {
    /// The group's DN (`CN=Camera Admins,OU=Groups,DC=example,DC=com`) or its
    /// name (`Camera Admins`, matched against the first part of the DN).
    pub group: String,
    pub role: Role,
    /// Cameras its members may use; empty: every camera.
    #[serde(default)]
    pub cameras: Vec<String>,
}

/// The `accounts.directory` section of the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectoryConfig {
    pub enabled: bool,
    /// What the sign-in card calls these accounts ("Company account").
    pub label: String,
    /// `ldaps://host[:port]` or `ldap://host[:port]`.
    pub url: String,
    /// StartTLS on an `ldap://` address.
    pub starttls: bool,
    /// An `ldap://` address without StartTLS: passwords cross the network
    /// readable. Off by default.
    pub allow_insecure_ldap: bool,
    /// A PEM file of the certificate authorities trusted instead of the
    /// public ones.
    pub ca_file: String,
    /// The SHA-256 of the only server certificate accepted.
    pub fingerprint: String,
    /// Where users and groups are searched.
    pub base_dn: String,
    /// The service account that searches.
    pub bind_dn: String,
    /// Its password, sealed ([`secret`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_password: Option<SealedSecret>,
    /// Which entries are users (an LDAP filter; empty: any entry).
    pub user_filter: String,
    /// The attributes a typed name is compared with; the first one is the
    /// user's name on this recorder.
    pub username_attributes: Vec<String>,
    /// The user attribute listing their groups' DNs.
    pub group_attribute: String,
    /// Also groups the user is in through other groups (Active Directory's
    /// in-chain rule; other servers may not support it).
    pub nested_groups: bool,
    pub mappings: Vec<GroupMapping>,
    /// Skip NeuroWatch's own two-step sign-in for directory users.
    pub trust_directory_mfa: bool,
    pub recheck_interval_secs: u64,
}

pub const DEFAULT_USER_FILTER: &str = "(&(objectCategory=person)(objectClass=user))";

impl Default for DirectoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            label: "Directory".into(),
            url: String::new(),
            starttls: false,
            allow_insecure_ldap: false,
            ca_file: String::new(),
            fingerprint: String::new(),
            base_dn: String::new(),
            bind_dn: String::new(),
            bind_password: None,
            user_filter: DEFAULT_USER_FILTER.into(),
            username_attributes: vec!["sAMAccountName".into(), "userPrincipalName".into()],
            group_attribute: "memberOf".into(),
            nested_groups: false,
            mappings: Vec::new(),
            trust_directory_mfa: false,
            recheck_interval_secs: DEFAULT_RECHECK_SECS,
        }
    }
}

fn plain_text(value: &str, what: &str, max: usize) -> Result<(), String> {
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(format!("{what} is too long or has control characters"));
    }
    Ok(())
}

impl DirectoryConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// How often signed-in users are checked again, within the limits.
    pub fn recheck_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.recheck_interval_secs
                .clamp(MIN_RECHECK_SECS, MAX_RECHECK_SECS),
        )
    }

    /// The attribute naming users on this recorder.
    pub fn name_attribute(&self) -> &str {
        self.username_attributes
            .first()
            .map_or("sAMAccountName", String::as_str)
    }

    /// Why these settings cannot be saved, or `Ok`. Every field is checked
    /// for its form; turned on, everything sign-in needs must be there.
    pub fn validate(&self) -> Result<(), String> {
        plain_text(&self.label, "The name shown at sign-in", 64)?;
        plain_text(&self.url, "The directory address", MAX_TEXT)?;
        plain_text(&self.ca_file, "The CA certificate file", MAX_TEXT)?;
        plain_text(&self.base_dn, "The base DN", MAX_TEXT)?;
        plain_text(&self.bind_dn, "The bind DN", MAX_TEXT)?;
        tls::check_trust(self)?;
        filter::check_user_filter(&self.user_filter)?;
        if self.username_attributes.is_empty() || self.username_attributes.len() > 4 {
            return Err("Give one to four sign-in name attributes".into());
        }
        if let Some(bad) = self
            .username_attributes
            .iter()
            .chain(std::iter::once(&self.group_attribute))
            .find(|a| !filter::valid_attribute(a))
        {
            return Err(format!("'{bad}' is not an attribute name"));
        }
        if !(MIN_RECHECK_SECS..=MAX_RECHECK_SECS).contains(&self.recheck_interval_secs) {
            return Err(format!(
                "Re-check signed-in users every {} minute to {} hours",
                MIN_RECHECK_SECS / 60,
                MAX_RECHECK_SECS / 3600
            ));
        }
        if self.mappings.len() > MAX_MAPPINGS {
            return Err(format!("At most {MAX_MAPPINGS} group mappings"));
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
        if !self.url.trim().is_empty() {
            tls::Endpoint::of(self)?;
        }
        if !self.enabled {
            return Ok(());
        }
        tls::Endpoint::of(self)?;
        if self.base_dn.trim().is_empty() {
            return Err("Enter the base DN where users are found".into());
        }
        if self.bind_dn.trim().is_empty() || self.bind_password.is_none() {
            return Err(
                "Enter the service account (bind DN and password) that looks users up".into(),
            );
        }
        if self.mappings.is_empty() {
            return Err(
                "Map at least one directory group to a role, or nobody could sign in".into(),
            );
        }
        Ok(())
    }

    /// Whether `other` sends the service account's password somewhere else
    /// (another server or account): it must then be entered again.
    pub fn password_goes_elsewhere(&self, other: &Self) -> bool {
        let endpoint = |c: &Self| {
            tls::Endpoint::of(&Self {
                allow_insecure_ldap: true,
                starttls: c.starttls && c.url.trim_start().starts_with("ldap:"),
                ..c.clone()
            })
            .map(|e| (e.host.to_lowercase(), e.port, e.security))
            .ok()
        };
        endpoint(self) != endpoint(other)
            || filter::normalize_dn(&self.bind_dn) != filter::normalize_dn(&other.bind_dn)
    }

    /// The settings as an admin sees them: never the password, only whether
    /// one is stored.
    pub fn view(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "label": self.label,
            "url": self.url,
            "starttls": self.starttls,
            "allow_insecure_ldap": self.allow_insecure_ldap,
            "ca_file": self.ca_file,
            "fingerprint": self.fingerprint,
            "base_dn": self.base_dn,
            "bind_dn": self.bind_dn,
            "has_bind_password": self.bind_password.is_some(),
            "user_filter": self.user_filter,
            "username_attributes": self.username_attributes,
            "group_attribute": self.group_attribute,
            "nested_groups": self.nested_groups,
            "mappings": self.mappings,
            "trust_directory_mfa": self.trust_directory_mfa,
            "recheck_interval_secs": self.recheck_interval_secs,
        })
    }

    /// `self` with the fields `changes` (an `accounts.set_directory` or
    /// `accounts.test_directory` request) sets. The password is not one of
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
        text("url", &mut next.url)?;
        flag("starttls", &mut next.starttls)?;
        flag("allow_insecure_ldap", &mut next.allow_insecure_ldap)?;
        text("ca_file", &mut next.ca_file)?;
        text("fingerprint", &mut next.fingerprint)?;
        text("base_dn", &mut next.base_dn)?;
        text("bind_dn", &mut next.bind_dn)?;
        text("user_filter", &mut next.user_filter)?;
        text("group_attribute", &mut next.group_attribute)?;
        flag("nested_groups", &mut next.nested_groups)?;
        flag("trust_directory_mfa", &mut next.trust_directory_mfa)?;
        if let Some(value) = changes.get("username_attributes").filter(|v| !v.is_null()) {
            let list: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| "'username_attributes' must be a list of attribute names")?;
            next.username_attributes = list
                .into_iter()
                .map(|a| a.trim().to_owned())
                .filter(|a| !a.is_empty())
                .collect();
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
        if next.label.is_empty() {
            next.label = Self::default().label;
        }
        Ok(next)
    }
}

/// A directory user as this recorder keeps them (created at their first
/// sign-in). Never their password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryUser {
    /// `directory:<name>`, in lower case.
    pub username: String,
    /// Their entry's DN when last read.
    pub dn: String,
    pub role: Role,
    #[serde(default)]
    pub cameras: Vec<String>,
    /// NeuroWatch's own two-step sign-in, when they turned it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_step: Option<TwoStep>,
}

impl DirectoryUser {
    pub fn view(&self) -> Value {
        json!({
            "username": self.username,
            "role": self.role,
            "cameras": if self.role == Role::Admin { Vec::new() } else { self.cameras.clone() },
            "two_step": self.two_step.is_some(),
            "source": "directory",
        })
    }
}

/// The name a directory login has on this recorder.
pub fn qualified(login: &str) -> String {
    format!("{PREFIX}{}", login.trim().to_lowercase())
}

pub fn is_directory_name(name: &str) -> bool {
    name.get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
}

/// Whether `typed` can be looked up as a directory name: not empty, not too
/// long, no control characters. Its characters are escaped in every search.
pub fn valid_typed_name(typed: &str) -> bool {
    let typed = typed.trim();
    !typed.is_empty()
        && typed.chars().count() <= MAX_TYPED_NAME
        && !typed.chars().any(char::is_control)
}

/// Which accounts an `auth.login` signs in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Local,
    Directory,
}

/// Where `auth.login` with this `auth_source` (`local`, `directory`, or
/// `auto` / none) and user name goes. `auto` keeps every older client
/// working: local accounts, unless directory sign-in is on and no local
/// user has that name.
pub fn route(
    accounts: &super::AccountsConfig,
    auth_source: Option<&str>,
    username: &str,
) -> Result<Route, &'static str> {
    match auth_source {
        Some("local") => Ok(Route::Local),
        Some("directory") => Ok(Route::Directory),
        None | Some("auto") => Ok(
            if accounts.directory_active() && accounts.user(username.trim()).is_none() {
                Route::Directory
            } else {
                Route::Local
            },
        ),
        Some(_) => Err("'auth_source' must be directory, local or auto"),
    }
}

/// A role and cameras the directory's groups give a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub role: Role,
    /// Empty: every camera.
    pub cameras: Vec<String>,
}

/// What `mappings` give a member of `groups` (DNs): the highest role any
/// matching mapping gives, with the cameras of the mappings giving that role
/// (every camera if one of them lists none, else all they list). `None`: no
/// mapping matches.
pub fn resolve(mappings: &[GroupMapping], groups: &[String]) -> Option<Grant> {
    let matching: Vec<&GroupMapping> = mappings
        .iter()
        .filter(|m| groups.iter().any(|g| filter::group_matches(&m.group, g)))
        .collect();
    grant_of(&matching)
}

/// What the mappings that match a user give (see [`resolve`]): the highest
/// role, with the cameras of the mappings giving it. Single sign-on
/// (`crate::accounts::oidc`) matches its groups its own way and shares this.
pub fn grant_of(matching: &[&GroupMapping]) -> Option<Grant> {
    let role = matching.iter().map(|m| m.role).max()?;
    if role == Role::Admin {
        return Some(Grant {
            role,
            cameras: Vec::new(),
        });
    }
    let same: Vec<&&GroupMapping> = matching.iter().filter(|m| m.role == role).collect();
    let cameras = if same.iter().any(|m| m.cameras.is_empty()) {
        Vec::new()
    } else {
        let mut all: Vec<String> = Vec::new();
        for camera in same.iter().flat_map(|m| m.cameras.iter()) {
            if !all.contains(camera) {
                all.push(camera.clone());
            }
        }
        all
    };
    Some(Grant { role, cameras })
}

/// A user's directory entry, as the directory says now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryAccount {
    pub dn: String,
    /// Their name ([`DirectoryConfig::name_attribute`]), or what they typed
    /// when the entry has none.
    pub login: String,
    /// DNs of their groups.
    pub groups: Vec<String>,
    /// Turned off in the directory (Active Directory's `ACCOUNTDISABLE`).
    pub disabled: bool,
}

/// Active Directory's `userAccountControl` flag of a turned-off account.
pub const ACCOUNTDISABLE: i64 = 0x0002;

/// Whether a `userAccountControl` value marks the account turned off.
pub fn disabled_by(user_account_control: Option<&str>) -> bool {
    user_account_control
        .and_then(|v| v.trim().parse::<i64>().ok())
        .is_some_and(|flags| flags & ACCOUNTDISABLE != 0)
}

/// Why the directory did not answer as hoped. Messages are for admins and
/// logs: they never hold a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryError {
    /// The settings are incomplete or wrong.
    Settings(String),
    /// No connection (name, network, refused, timed out).
    Unreachable(String),
    /// TLS failed (certificate refused, StartTLS refused).
    Tls(String),
    /// The service account was refused.
    ServiceBind(String),
    /// No such user.
    NotFound,
    /// The name matches more than one entry.
    Ambiguous,
    /// The account is turned off in the directory.
    Disabled,
    /// Wrong password (or the directory refused the user's sign-in).
    InvalidCredentials,
    /// The server answered something unexpected.
    Protocol(String),
}

impl DirectoryError {
    /// Whether this says nothing about the user (the directory or its
    /// settings failed): not counted against them, and a signed-in user is
    /// kept for a while ([`recheck`]).
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Settings(_)
                | Self::Unreachable(_)
                | Self::Tls(_)
                | Self::ServiceBind(_)
                | Self::Protocol(_)
        )
    }

    /// A short code for the audit log.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Settings(_) => "directory_settings",
            Self::Unreachable(_) => "directory_unreachable",
            Self::Tls(_) => "directory_tls",
            Self::ServiceBind(_) => "service_account_refused",
            Self::NotFound => "unknown_user",
            Self::Ambiguous => "ambiguous_user",
            Self::Disabled => "account_disabled",
            Self::InvalidCredentials => "wrong_password",
            Self::Protocol(_) => "directory_error",
        }
    }
}

impl fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(text) | Self::Tls(text) => f.write_str(text),
            Self::Unreachable(text) => write!(f, "The directory server cannot be reached: {text}"),
            Self::ServiceBind(text) => write!(f, "The service account was refused: {text}"),
            Self::NotFound => f.write_str("No such user in the directory"),
            Self::Ambiguous => f.write_str("More than one directory entry has this name"),
            Self::Disabled => f.write_str("The account is turned off in the directory"),
            Self::InvalidCredentials => f.write_str("Wrong user name or password"),
            Self::Protocol(text) => write!(f, "The directory server answered unexpectedly: {text}"),
        }
    }
}

/// Talks to the directory. Every call uses the service account to look the
/// user up; [`Self::authenticate`] then checks their password.
#[async_trait::async_trait]
pub trait DirectoryClient: Send + Sync {
    /// `username`'s entry if `password` is theirs. An empty password is
    /// refused before anything is sent (an empty LDAP bind is anonymous, and
    /// servers accept it); so is a turned-off account.
    async fn authenticate(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
        password: &str,
    ) -> Result<DirectoryAccount, DirectoryError>;

    /// `username`'s entry now, without their password (re-checks, tests).
    async fn lookup(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
    ) -> Result<DirectoryAccount, DirectoryError>;

    /// Connect, protect the connection and sign in as the service account.
    async fn probe(
        &self,
        config: &DirectoryConfig,
        bind_password: &str,
    ) -> Result<(), DirectoryError>;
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

    const GUARDS: &str = "CN=Guards,OU=Groups,DC=example,DC=com";
    const NIGHT: &str = "CN=Night Shift,OU=Groups,DC=example,DC=com";
    const IT: &str = "CN=IT Admins,OU=Groups,DC=example,DC=com";

    #[test]
    fn the_highest_role_wins_and_its_cameras_combine() {
        let mappings = vec![
            mapping("Guards", Role::Viewer, &["gate"]),
            mapping(NIGHT, Role::Operator, &["yard"]),
            mapping("night shift", Role::Operator, &["dock", "yard"]),
            mapping("IT Admins", Role::Admin, &["ignored"]),
        ];
        let groups = |list: &[&str]| list.iter().map(|g| (*g).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            resolve(&mappings, &groups(&[GUARDS])),
            Some(Grant {
                role: Role::Viewer,
                cameras: vec!["gate".into()]
            })
        );
        // Operator beats viewer; the two operator mappings' cameras combine.
        assert_eq!(
            resolve(&mappings, &groups(&[GUARDS, NIGHT])),
            Some(Grant {
                role: Role::Operator,
                cameras: vec!["yard".into(), "dock".into()]
            })
        );
        // Admins have every camera.
        assert_eq!(
            resolve(&mappings, &groups(&[GUARDS, IT])),
            Some(Grant {
                role: Role::Admin,
                cameras: vec![]
            })
        );
        // A mapping with no cameras at the winning role: every camera.
        let mut all = mappings.clone();
        all.push(mapping("Guards", Role::Operator, &[]));
        assert_eq!(
            resolve(&all, &groups(&[GUARDS, NIGHT])),
            Some(Grant {
                role: Role::Operator,
                cameras: vec![]
            })
        );
        // A lower role's "every camera" does not widen a higher role.
        let lower_all = vec![
            mapping("Guards", Role::Viewer, &[]),
            mapping(NIGHT, Role::Operator, &["yard"]),
        ];
        assert_eq!(
            resolve(&lower_all, &groups(&[GUARDS, NIGHT])),
            Some(Grant {
                role: Role::Operator,
                cameras: vec!["yard".into()]
            })
        );
        // No mapped group: nothing.
        assert_eq!(
            resolve(&mappings, &groups(&["CN=Visitors,DC=example,DC=com"])),
            None
        );
        assert_eq!(resolve(&mappings, &[]), None);
        assert_eq!(resolve(&[], &groups(&[GUARDS])), None);
    }

    #[test]
    fn active_directory_disabled_accounts_are_recognised() {
        assert!(!disabled_by(Some("512")), "NORMAL_ACCOUNT");
        assert!(disabled_by(Some("514")), "NORMAL_ACCOUNT | ACCOUNTDISABLE");
        assert!(disabled_by(Some("66050")));
        assert!(!disabled_by(Some("66048")));
        assert!(!disabled_by(None) && !disabled_by(Some("not a number")));
    }

    #[test]
    fn directory_names_never_look_like_local_ones() {
        assert_eq!(qualified(" Ann@Example.COM "), "directory:ann@example.com");
        assert!(is_directory_name("Directory:ann") && !is_directory_name("ann"));
        for name in ["directory:ann", "directory:ann@example.com"] {
            assert!(!crate::accounts::valid_username(name), "{name}");
        }
        assert!(valid_typed_name("ann@example.com") && valid_typed_name("EXAMPLE\\ann"));
        assert!(!valid_typed_name("") && !valid_typed_name("  ") && !valid_typed_name("a\nb"));
        assert!(!valid_typed_name(&"a".repeat(MAX_TYPED_NAME + 1)));
        // A UPN is fine for the directory and still not a local name.
        assert!(!crate::accounts::valid_username("ann@example.com"));
    }

    fn complete() -> DirectoryConfig {
        DirectoryConfig {
            enabled: true,
            url: "ldaps://dc1.example.com".into(),
            base_dn: "DC=example,DC=com".into(),
            bind_dn: "CN=svc-nw,OU=Service,DC=example,DC=com".into(),
            bind_password: Some(SealedSecret {
                v: 1,
                key_id: "00".into(),
                nonce: "n".into(),
                data: "d".into(),
            }),
            mappings: vec![mapping("Guards", Role::Viewer, &[])],
            ..DirectoryConfig::default()
        }
    }

    #[test]
    fn turned_on_settings_need_a_server_a_service_account_and_a_mapping() {
        assert!(
            DirectoryConfig::default().validate().is_ok(),
            "off and empty"
        );
        assert!(complete().validate().is_ok());
        let cases: Vec<(DirectoryConfig, &str)> = vec![
            (
                DirectoryConfig {
                    url: String::new(),
                    ..complete()
                },
                "address",
            ),
            (
                DirectoryConfig {
                    url: "ldap://dc1".into(),
                    ..complete()
                },
                "not encrypted",
            ),
            (
                DirectoryConfig {
                    base_dn: " ".into(),
                    ..complete()
                },
                "base DN",
            ),
            (
                DirectoryConfig {
                    bind_password: None,
                    ..complete()
                },
                "service account",
            ),
            (
                DirectoryConfig {
                    mappings: vec![],
                    ..complete()
                },
                "nobody could sign in",
            ),
            (
                DirectoryConfig {
                    recheck_interval_secs: 30,
                    ..complete()
                },
                "Re-check",
            ),
            (
                DirectoryConfig {
                    recheck_interval_secs: 100_000,
                    ..complete()
                },
                "Re-check",
            ),
            (
                DirectoryConfig {
                    user_filter: "objectClass=user".into(),
                    ..complete()
                },
                "parentheses",
            ),
            (
                DirectoryConfig {
                    group_attribute: "member Of".into(),
                    ..complete()
                },
                "attribute",
            ),
            (
                DirectoryConfig {
                    username_attributes: vec![],
                    ..complete()
                },
                "attributes",
            ),
            (
                DirectoryConfig {
                    mappings: vec![mapping(" ", Role::Viewer, &[])],
                    ..complete()
                },
                "needs a group",
            ),
        ];
        for (config, says) in cases {
            let error = config.validate().unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
        // Plain ldap:// only when allowed.
        assert!(DirectoryConfig {
            url: "ldap://dc1".into(),
            allow_insecure_ldap: true,
            ..complete()
        }
        .validate()
        .is_ok());
        assert!(DirectoryConfig {
            url: "ldap://dc1".into(),
            starttls: true,
            ..complete()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn changes_apply_field_by_field_and_admins_lose_camera_lists() {
        let base = complete();
        let next = base
            .with_changes(&json!({
                "url": " ldaps://dc2.example.com ",
                "mappings": [{"group": " IT ", "role": "admin", "cameras": ["x"]},
                             {"group": "Guards", "role": "viewer", "cameras": ["gate"]}],
                "recheck_interval_secs": 600,
                "label": "",
            }))
            .unwrap();
        assert_eq!(next.url, "ldaps://dc2.example.com");
        assert_eq!(next.mappings[0], mapping("IT", Role::Admin, &[]));
        assert_eq!(next.mappings[1].cameras, vec!["gate".to_owned()]);
        assert_eq!(
            (next.recheck_interval_secs, next.label.as_str()),
            (600, "Directory")
        );
        assert_eq!(next.bind_dn, base.bind_dn, "untouched fields stay");
        assert!(base.with_changes(&json!({"enabled": "yes"})).is_err());
        assert!(base
            .with_changes(&json!({"mappings": [{"group": "x", "role": "boss"}]}))
            .is_err());
        // The password goes elsewhere only when the server or account changes.
        assert!(!base.password_goes_elsewhere(&DirectoryConfig {
            label: "Corp".into(),
            ..base.clone()
        }));
        assert!(!base.password_goes_elsewhere(&DirectoryConfig {
            bind_dn: "cn=svc-nw, ou=service, dc=example, dc=com".into(),
            ..base.clone()
        }));
        assert!(base.password_goes_elsewhere(&DirectoryConfig {
            url: "ldaps://evil.example".into(),
            ..base.clone()
        }));
        assert!(base.password_goes_elsewhere(&DirectoryConfig {
            url: "ldaps://dc1.example.com:1636".into(),
            ..base.clone()
        }));
        assert!(base.password_goes_elsewhere(&DirectoryConfig {
            bind_dn: "CN=other".into(),
            ..base.clone()
        }));
    }

    #[test]
    fn the_view_never_holds_the_password() {
        let view = complete().view();
        assert_eq!(view["has_bind_password"], true);
        let text = view.to_string();
        for hidden in ["\"bind_password\"", "\"nonce\"", "\"data\"", "key_id"] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
        assert_eq!(
            DirectoryConfig::default().view()["has_bind_password"],
            false
        );
    }
}
