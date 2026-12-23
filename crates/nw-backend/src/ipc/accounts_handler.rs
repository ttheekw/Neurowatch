//! IPC handler for `auth.*` and `accounts.*` ([`crate::accounts`]).
//!
//! Methods:
//!   auth.status: {token?} → {enabled, user: {username, role, cameras, two_step, recovery_codes_left} | null}
//!   auth.login: {username, password, two_step?: bool} → {token, user}; for a user with
//!     two-step sign-in: {two_step: {challenge, expires_in}} when the client
//!     sent `two_step: true`, else error -32004 (data {"two_step": true})
//!     naming the second step (older clients and scripts)
//!   auth.login_code: {challenge, code} → {token, user} (a 6-digit code or a recovery code)
//!   auth.logout: {token} → {}
//!   auth.change_password: {token, current, new} → {} (signs the user's other sessions out)
//!   auth.two_step_begin: {token, password} → {secret, uri, qr_svg, expires_in}: the only answer
//!     that carries the secret, before it is confirmed
//!   auth.two_step_confirm: {token, code} → {recovery_codes} (turns it on; shown once)
//!   auth.two_step_recovery_codes: {token, code} → {recovery_codes} (a new set; the old one stops working)
//!   auth.two_step_disable: {token, password, code} → {} (a code or a recovery code)
//!   accounts.get: {} → {enabled, users: [UserView]} (never password hashes or secrets)
//!   accounts.set_user: {username, role, cameras?, password?} → {users} (a new user needs a password)
//!   accounts.remove_user: {username} → {users}
//!   accounts.set_enabled: {enabled} → {enabled} (needs an admin)
//!   accounts.reset_two_step: {username} → {enabled, users} (an admin turns a user's two-step sign-in off)
//!
//! Directory sign-in (LDAP, Active Directory; [`crate::accounts::directory`]):
//!   auth.status also says {directory: {enabled, label?, local_fallback}}: never an
//!     address, DN or secret
//!   auth.login also takes `auth_source`: `directory`, `local` or `auto` (the default:
//!     local accounts, unless directory sign-in is on and no local user has the name)
//!   accounts.get also returns {directory: {settings, has_bind_password}, directory_users}
//!   accounts.set_directory: {directory: {fields…, bind_password?}} → {directory}
//!   accounts.test_directory: {directory?: {fields…, bind_password?}, username?} →
//!     {ok, error?, user?: {dn, login, groups, disabled, role, cameras}} (no session)
//!
//! Single sign-on (OpenID Connect; [`crate::accounts::oidc`]):
//!   auth.status also says {oidc: {enabled, label?}}: never an address, client or secret
//!   auth.oidc_begin: {} → {flow_id, authorize_url, expires_in_secs, label}: starts the
//!     loopback listener; the app opens `authorize_url` in the system browser
//!   auth.oidc_poll: {flow_id} → {status: pending | complete | failed | cancelled | expired,
//!     token?, user?, two_step?: {challenge, expires_in}, error?}; a finished answer is
//!     given once
//!   auth.oidc_cancel: {flow_id} → {cancelled} (its listener stops at once)
//!   accounts.get also returns {oidc: {settings, has_client_secret}, oidc_users}
//!   accounts.oidc.get: {} → {oidc}
//!   accounts.oidc.set: {oidc: {fields…, client_secret?, clear_client_secret?}} → {oidc}
//!   accounts.oidc.test: {oidc?: {fields…}} → {ok, error?, issuer?, endpoints…, jwks_keys?,
//!     warnings?} (no secret sent, nothing saved)
//!   auth.two_step_begin / auth.two_step_disable take no password from a single sign-on
//!     user, whose session must then be at most 10 minutes old
//!
//! SAML 2.0 single sign-on ([`crate::accounts::saml`]):
//!   auth.status also says {saml: {enabled, label?}}: never an address or certificate
//!   auth.saml_begin: {} → {flow_id, authorize_url, expires_in_secs, label}: starts the
//!     loopback ACS listener; the app opens `authorize_url` (with the AuthnRequest) in the
//!     system browser
//!   auth.saml_poll: {flow_id} → as auth.oidc_poll
//!   auth.saml_cancel: {flow_id} → {cancelled}
//!   accounts.get also returns {saml, saml_users}
//!   accounts.saml.get: {} → {saml}
//!   accounts.saml.set: {saml: {fields…}} → {saml}
//!   accounts.saml.test: {saml?: {fields…}} → {ok, errors, warnings, certificates, metadata,
//!     sp_entity_id, acs_url} (nothing saved)
//!   accounts.saml.import_metadata: {xml} or {url, ca_file?, fingerprint?} → {ok, error?,
//!     entity_id?, sso_url?, idp_certificates?, certificates?, warnings?} (nothing saved)
//!   accounts.saml.sp_metadata: {saml?: {fields…}} → {xml, sp_entity_id, acs_url}
//!   two-step sign-in and passwords work for a SAML user as for an OpenID Connect one
//!
//! The IPC server's gate ([`super::handler::RpcHandler::dispatch_gated`])
//! decides who may call which: sign-in itself is open, a user's own
//! `auth.two_step_*` needs their session, `accounts.*` needs an admin once
//! accounts are on.
//!
//! Wrong passwords and wrong codes count toward the same per-name lockout,
//! on every method here that checks one except `auth.change_password`.
//! Logs name the user and what happened, never a code, secret, challenge or
//! recovery code.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nw_core::ipc::RpcError;
use nw_core::json::ValueExt;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::accounts::directory::{self as dir, DirectoryClient};
use crate::accounts::two_step::{self, Code, TwoStep};
use crate::accounts::{
    self, AccountsConfig, LocalUser, Login, PasswordHash, Role, Session, Sessions, Source, UserView,
};
use crate::app_state::AppState;
use crate::audit::{Action, AuditLog, Caller, NewEntry};

#[path = "accounts_directory.rs"]
mod directory;
#[path = "accounts_oidc.rs"]
mod oidc_methods;
#[path = "accounts_saml.rs"]
mod saml_methods;

/// Seconds since 1970, for the code's time step.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// `auth.login`: this user needs a second step this client did not ask for.
pub const TWO_STEP_REQUIRED: i32 = -32004;
const CANNOT_CHECK: &str = "Two-step sign-in cannot be checked for this account on this \
     recorder. Ask an admin to reset two-step sign-in for you.";
const START_AGAIN: &str = "The sign-in took too long or was already used; start again.";
const WRONG_CODE: &str = "wrong code";
const LAST_WRONG_CODE: &str = "Wrong code. Sign in again with your password. If codes keep \
     failing, check that the clocks of this computer and your phone are right.";
const ALREADY_USED: &str = "this code was already used; wait for the next one";
const IS_OFF: &str = "two-step sign-in is off for this account";

pub struct AccountsHandler {
    state: Arc<RwLock<AppState>>,
    clock: Clock,
    directory: Arc<dyn DirectoryClient>,
    oidc_client: Arc<crate::accounts::oidc::provider::OidcClient>,
    oidc_flows: Arc<crate::accounts::oidc::flow::Flows>,
    saml_flows: Arc<crate::accounts::oidc::flow::Flows>,
    saml_replay: Arc<crate::accounts::saml::replay::ReplayCache>,
}

/// Whose two-step sign-in a request is about: a local, directory or single
/// sign-on user.
#[derive(Clone)]
struct Owner {
    username: String,
    two_step: Option<TwoStep>,
    /// A local user's password; none for a directory user (the directory
    /// checks theirs) or a single sign-on user (who has none here).
    password: Option<PasswordHash>,
    oidc: bool,
    saml: bool,
}

impl Owner {
    fn of(accounts: &AccountsConfig, name: &str) -> Option<Self> {
        if dir::is_directory_name(name) {
            accounts
                .directory_user(name)
                .filter(|_| accounts.directory_active())
                .map(|u| Self {
                    username: u.username.clone(),
                    two_step: u.two_step.clone(),
                    password: None,
                    oidc: false,
                    saml: false,
                })
        } else if crate::accounts::saml::is_saml_name(name) {
            accounts
                .saml_user(name)
                .filter(|_| accounts.saml_active())
                .map(|u| Self {
                    username: u.username.clone(),
                    two_step: u.two_step.clone(),
                    password: None,
                    oidc: false,
                    saml: true,
                })
        } else if crate::accounts::oidc::is_oidc_name(name) {
            accounts
                .oidc_user(name)
                .filter(|_| accounts.oidc_active())
                .map(|u| Self {
                    username: u.username.clone(),
                    two_step: u.two_step.clone(),
                    password: None,
                    oidc: true,
                    saml: false,
                })
        } else {
            accounts.user(name).map(|u| Self {
                username: u.username.clone(),
                two_step: u.two_step.clone(),
                password: Some(u.password.clone()),
                oidc: false,
                saml: false,
            })
        }
    }

    fn is_directory(&self) -> bool {
        self.password.is_none() && !self.sso()
    }

    /// A single sign-on user (OpenID Connect or SAML): no password here.
    fn sso(&self) -> bool {
        self.oidc || self.saml
    }
}

fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params[key]
        .as_str()
        .ok_or_else(|| RpcError::invalid_params(format!("Missing '{key}'")))
}

/// PBKDF2 is deliberately slow: off the async workers.
async fn hash(password: String) -> Result<PasswordHash, RpcError> {
    tokio::task::spawn_blocking(move || PasswordHash::new(&password))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| RpcError::internal("Could not hash the password"))
}

async fn verify(stored: PasswordHash, password: String) -> bool {
    tokio::task::spawn_blocking(move || stored.verify(&password))
        .await
        .unwrap_or(false)
}

fn system_clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An error after which the client must start the sign-in again.
fn start_again(message: &str) -> RpcError {
    RpcError {
        code: -32602,
        message: message.into(),
        data: Some(json!({"restart": true})),
    }
}

/// A refused `auth.login_code`: why, for the audit log (none: not recorded,
/// as sign-in is off), and the error answered.
type Refused = (Option<&'static str>, RpcError);

/// A code step without a challenge or a code (audit reason).
const INVALID_REQUEST: &str = "invalid_request";
/// The challenge is unknown, ended (too late, too many wrong codes, used,
/// or the user's password or two-step sign-in changed) or its user can no
/// longer sign in.
const CHALLENGE_INVALID: &str = "challenge_invalid";
/// The audit log's target when no challenge names the user.
const UNKNOWN_USER: &str = "[unknown]";

/// The audit entry of a sign-in's code step, with `first`: whom the
/// challenge was for and its first step's details (see
/// [`Sessions::challenge_audit`]). A sign-in names its user as the actor; a
/// refusal says `unknown` and why. Never the code or the challenge.
fn audit_code_step(
    audit: &AuditLog,
    caller: &Caller,
    first: Option<(String, Value)>,
    outcome: &Result<Value, Refused>,
) {
    let (challenged, first_step) = first.unzip();
    match outcome {
        Ok(answer) => {
            let name = answer
                .pointer("/user/username")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(challenged)
                .unwrap_or_else(|| UNKNOWN_USER.to_owned());
            // The first step's details (its method; for single sign-on,
            // the provider's MFA), and that a code was given.
            let mut details = match first_step {
                Some(Value::Object(fields)) => Value::Object(fields),
                _ => json!({}),
            };
            details.set("second_step", json!(true));
            let who = Caller {
                actor: name.clone(),
                source: caller.source.clone(),
                label: None,
            };
            audit.record(NewEntry::new(&who, Action::SignInOk, name, details, true));
        }
        Err((None, _)) => {}
        Err((Some(reason), _)) => {
            let mut details = json!({"reason": reason, "second_step": true});
            if let Some(method) = first_step.as_ref().and_then(|d| d.get("method")) {
                details.set("method", method.clone());
            }
            let who = Caller {
                actor: "unknown".into(),
                source: caller.source.clone(),
                label: None,
            };
            audit.record(NewEntry::new(
                &who,
                Action::SignInFailed,
                challenged.unwrap_or_else(|| UNKNOWN_USER.to_owned()),
                details,
                false,
            ));
        }
    }
}

/// The signed-in user as clients see themselves.
fn user_json(accounts: &AccountsConfig, session: &Session) -> Value {
    let two_step = accounts.two_step_of(&session.username);
    json!({
        "username": session.username,
        "role": session.role,
        "cameras": session.cameras,
        "two_step": two_step.is_some(),
        "recovery_codes_left": two_step.map_or(0, |t| t.recovery.len()),
        "source": session.source(),
    })
}

/// A code that passed, and what using it changes.
enum Proof {
    /// An authenticator code of this time step.
    Step(u64),
    /// The recovery code stored with this salt.
    Recovery(String),
}

impl Proof {
    fn kind(&self) -> &'static str {
        match self {
            Self::Step(_) => "authenticator code",
            Self::Recovery(_) => "recovery code",
        }
    }
}

/// Use up `proof` for `username`: its step becomes the last one accepted,
/// or its recovery code is removed. Refused if already used (replay, or two
/// requests at once: this runs under the state's write lock).
fn spend(accounts: &mut AccountsConfig, username: &str, proof: &Proof) -> Result<(), String> {
    let two_step = accounts
        .two_step_slot(username)
        .and_then(|slot| slot.as_mut())
        .ok_or(IS_OFF)?;
    match proof {
        Proof::Step(step) if *step > two_step.last_step => two_step.last_step = *step,
        Proof::Step(_) => return Err(ALREADY_USED.into()),
        Proof::Recovery(salt) => {
            let index = two_step
                .recovery
                .iter()
                .position(|r| &r.salt == salt)
                .ok_or(ALREADY_USED)?;
            two_step.recovery.remove(index);
        }
    }
    Ok(())
}

/// Where a local or directory user's two-step sign-in is stored.
fn two_step_slot<'a>(
    accounts: &'a mut AccountsConfig,
    username: &str,
) -> Result<&'a mut Option<TwoStep>, String> {
    accounts
        .two_step_slot(username)
        .ok_or_else(|| "user not found".into())
}

impl AccountsHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self {
            state,
            clock: Arc::new(system_clock),
            directory: Arc::new(dir::ldap::LdapDirectory),
            oidc_client: Arc::default(),
            oidc_flows: Arc::default(),
            saml_flows: Arc::default(),
            saml_replay: Arc::default(),
        }
    }

    /// Directory answers from `client` instead of a server (tests).
    #[cfg(test)]
    pub fn with_directory_client(mut self, client: Arc<dyn DirectoryClient>) -> Self {
        self.directory = client;
        self
    }

    /// Codes checked against `clock` instead of the system's time (tests).
    #[cfg(test)]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        self.dispatch_as(method, params, &Caller::system()).await
    }

    /// `dispatch` for `caller`: directory sign-ins and the code step of
    /// every two-step sign-in are audited here (the audit hook leaves them
    /// to this handler, which knows the outcome).
    pub async fn dispatch_as(
        &self,
        method: &str,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        match method {
            "auth.status" => {
                let st = self.state.read().await;
                let user = params["token"].as_str().and_then(|token| {
                    st.sessions
                        .session(&st.config.accounts, token)
                        .map(|session| user_json(&st.config.accounts, &session))
                });
                Ok(json!({
                    "enabled": st.config.accounts.enabled,
                    "user": user,
                    "directory": directory::status(&st.config.accounts),
                    "oidc": oidc_methods::status(&st.config.accounts),
                    "saml": saml_methods::status(&st.config.accounts),
                }))
            }
            "auth.login" => {
                let route = {
                    let st = self.state.read().await;
                    dir::route(
                        &st.config.accounts,
                        params["auth_source"].as_str(),
                        params["username"].as_str().unwrap_or_default(),
                    )
                    .map_err(RpcError::invalid_params)?
                };
                match route {
                    dir::Route::Local => self.login(params).await,
                    dir::Route::Directory => self.login_directory(params, caller).await,
                }
            }
            "auth.login_code" => self.login_code(params, caller).await,
            "auth.oidc_begin" => self.oidc_begin(caller).await,
            "auth.oidc_poll" => self.oidc_poll(params),
            "auth.oidc_cancel" => self.oidc_cancel(params),
            "auth.saml_begin" => self.saml_begin(caller).await,
            "auth.saml_poll" => self.saml_poll(params),
            "auth.saml_cancel" => self.saml_cancel(params),
            "auth.logout" => {
                if let Some(token) = params["token"].as_str() {
                    Arc::clone(&self.state.read().await.sessions).logout(token);
                }
                Ok(json!({}))
            }
            "auth.change_password" => self.change_password(params).await,
            "auth.two_step_begin" => self.two_step_begin(params).await,
            "auth.two_step_confirm" => self.two_step_confirm(params).await,
            "auth.two_step_recovery_codes" => self.two_step_recovery_codes(params).await,
            "auth.two_step_disable" => self.two_step_disable(params).await,
            "accounts.get" => {
                let st = self.state.read().await;
                Ok(Self::view(&st.config.accounts))
            }
            "accounts.set_user" => self.set_user(params).await,
            "accounts.set_directory" => self.set_directory(params, caller).await,
            "accounts.test_directory" => self.test_directory(params).await,
            "accounts.oidc.get" => Ok(self.oidc_get().await),
            "accounts.oidc.set" => self.oidc_set(params, caller).await,
            "accounts.oidc.test" => self.oidc_test(params).await,
            "accounts.saml.get" => Ok(self.saml_get().await),
            "accounts.saml.set" => self.saml_set(params, caller).await,
            "accounts.saml.test" => self.saml_test(params).await,
            "accounts.saml.import_metadata" => self.saml_import_metadata(params).await,
            "accounts.saml.sp_metadata" => self.saml_sp_metadata(params).await,
            "accounts.remove_user" => {
                let username = text(params, "username")?.to_owned();
                self.change(|accounts| {
                    // A directory user's record (made again at their next
                    // sign-in, without their two-step sign-in).
                    if dir::is_directory_name(&username) {
                        let before = accounts.directory_users.len();
                        accounts
                            .directory_users
                            .retain(|u| !u.username.eq_ignore_ascii_case(&username));
                        if accounts.directory_users.len() == before {
                            return Err("user not found".into());
                        }
                        return Ok(());
                    }
                    // A SAML user's record, likewise.
                    if crate::accounts::saml::is_saml_name(&username) {
                        let before = accounts.saml_users.len();
                        accounts
                            .saml_users
                            .retain(|u| !u.username.eq_ignore_ascii_case(&username));
                        if accounts.saml_users.len() == before {
                            return Err("user not found".into());
                        }
                        return Ok(());
                    }
                    // A single sign-on user's record, likewise.
                    if crate::accounts::oidc::is_oidc_name(&username) {
                        let before = accounts.oidc_users.len();
                        accounts
                            .oidc_users
                            .retain(|u| !u.username.eq_ignore_ascii_case(&username));
                        if accounts.oidc_users.len() == before {
                            return Err("user not found".into());
                        }
                        return Ok(());
                    }
                    let before = accounts.users.len();
                    accounts
                        .users
                        .retain(|u| !u.username.eq_ignore_ascii_case(&username));
                    if accounts.users.len() == before {
                        return Err("user not found".into());
                    }
                    Ok(())
                })
                .await?;
                Arc::clone(&self.state.read().await.sessions).end_user(&username);
                Ok(Self::view(&self.state.read().await.config.accounts))
            }
            "accounts.set_enabled" => {
                let enabled = params["enabled"]
                    .as_bool()
                    .ok_or_else(|| RpcError::invalid_params("Missing 'enabled'"))?;
                self.change(|accounts| {
                    accounts.enabled = enabled;
                    Ok(())
                })
                .await?;
                tracing::info!(enabled, "Sign-in requirement changed");
                Ok(json!({"enabled": enabled}))
            }
            "accounts.reset_two_step" => {
                let username = text(params, "username")?.to_owned();
                self.change(|accounts| {
                    *two_step_slot(accounts, &username)? = None;
                    Ok(())
                })
                .await?;
                Arc::clone(&self.state.read().await.sessions).end_two_step(&username);
                tracing::info!(username = %username, "Two-step sign-in reset by an admin");
                Ok(Self::view(&self.state.read().await.config.accounts))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    fn view(accounts: &AccountsConfig) -> Value {
        let users: Vec<UserView> = accounts.users.iter().map(UserView::from).collect();
        let directory_users: Vec<Value> = accounts
            .directory_users
            .iter()
            .map(dir::DirectoryUser::view)
            .collect();
        let oidc_users: Vec<Value> = accounts
            .oidc_users
            .iter()
            .map(crate::accounts::oidc::OidcUser::view)
            .collect();
        let saml_users: Vec<Value> = accounts
            .saml_users
            .iter()
            .map(crate::accounts::saml::SamlUser::view)
            .collect();
        json!({
            "enabled": accounts.enabled,
            "users": users,
            "directory": accounts.directory.view(),
            "directory_users": directory_users,
            "oidc": accounts.oidc.view(),
            "oidc_users": oidc_users,
            "saml": accounts.saml.view(),
            "saml_users": saml_users,
        })
    }

    /// Apply `edit` to a copy of the accounts; keep it only if valid and saved.
    async fn change(
        &self,
        edit: impl FnOnce(&mut AccountsConfig) -> Result<(), String>,
    ) -> Result<(), RpcError> {
        oidc_methods::change_accounts(&self.state, edit).await
    }

    /// For a single sign-on user (no password here): `Err` unless the
    /// session in `params` began within [`oidc_methods::REAUTH_WINDOW`].
    async fn recently_signed_in(&self, params: &Value) -> Result<(), RpcError> {
        let token = text(params, "token")?;
        let sessions = Arc::clone(&self.state.read().await.sessions);
        match sessions.session_age(token) {
            Some(age) if age <= oidc_methods::REAUTH_WINDOW => Ok(()),
            _ => Err(RpcError::invalid_params(oidc_methods::SIGN_IN_AGAIN)),
        }
    }

    /// The user behind `params.token`, the sessions and the key file's path.
    async fn signed_in(&self, params: &Value) -> Result<(Owner, Arc<Sessions>, PathBuf), RpcError> {
        let token = text(params, "token")?;
        let st = self.state.read().await;
        let user = st
            .sessions
            .session(&st.config.accounts, token)
            .and_then(|session| Owner::of(&st.config.accounts, &session.username))
            .ok_or_else(|| RpcError::invalid_params("Sign in again first"))?;
        Ok((
            user,
            Arc::clone(&st.sessions),
            two_step::key_path(&st.config_path),
        ))
    }

    /// Whether `code` is a valid code for `user` now: a 6-digit code later
    /// than the last one used, or (if `recovery`) an unused recovery code.
    /// `Err` (fail closed, not counted as a guess) when the secret cannot be
    /// opened: the key file is missing, unreadable or not the one it was
    /// sealed with.
    async fn check_code(
        &self,
        key_path: &std::path::Path,
        user: &Owner,
        code: &str,
        recovery: bool,
    ) -> Result<Option<Proof>, RpcError> {
        let two_step = user
            .two_step
            .as_ref()
            .ok_or_else(|| RpcError::invalid_params(IS_OFF))?;
        match two_step::classify(code) {
            Code::Totp(code) => {
                let secret = two_step::load_key(key_path)
                    .map_err(|error| {
                        tracing::error!(username = %user.username, kind = ?error.kind(),
                            "Two-step sign-in key missing or unreadable; the code cannot be checked");
                        RpcError::invalid_params(CANNOT_CHECK)
                    })
                    .and_then(|key| {
                        two_step::open(&key, &user.username, &two_step.secret).map_err(|error| {
                            tracing::error!(username = %user.username, reason = ?error,
                                "Two-step secret does not open with this recorder's key; the code cannot be checked");
                            RpcError::invalid_params(CANNOT_CHECK)
                        })
                    })?;
                let now = (self.clock)();
                Ok(two_step::match_step(&secret, &code, now, two_step.last_step).map(Proof::Step))
            }
            Code::Recovery(code) if recovery => {
                let hashes = two_step.recovery.clone();
                let found = tokio::task::spawn_blocking(move || {
                    two_step::match_recovery(&code, &hashes)
                        .and_then(|index| hashes.get(index).map(|h| h.salt.clone()))
                })
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
                Ok(found.map(Proof::Recovery))
            }
            _ => Ok(None),
        }
    }

    async fn login(&self, params: &Value) -> Result<Value, RpcError> {
        let username = text(params, "username")?.to_owned();
        let password = text(params, "password")?.to_owned();
        let asks_for_code = params["two_step"].as_bool().unwrap_or(false);
        let (accounts, sessions) = {
            let st = self.state.read().await;
            if !st.config.accounts.enabled {
                return Err(RpcError::invalid_params("Sign-in is not turned on"));
            }
            (st.config.accounts.clone(), Arc::clone(&st.sessions))
        };
        let upgrade_from = accounts
            .user(&username)
            .filter(|user| user.password.needs_upgrade())
            .map(|user| {
                (
                    user.username.clone(),
                    user.password.clone(),
                    password.clone(),
                )
            });
        let outcome = tokio::task::spawn_blocking(move || {
            sessions.check_password(&accounts, &username, &password)
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
        .map_err(RpcError::invalid_params)?;
        // The password was right and is in hand: store it with today's rounds.
        if let Some((name, old, password)) = upgrade_from {
            match hash(password).await {
                Ok(fresh) => {
                    let upgraded = self
                        .change(move |accounts| {
                            if let Some(user) = accounts
                                .users
                                .iter_mut()
                                .find(|u| u.username.eq_ignore_ascii_case(&name))
                                .filter(|u| u.password == old)
                            {
                                user.password = fresh;
                            }
                            Ok(())
                        })
                        .await;
                    if let Err(error) = upgraded {
                        tracing::warn!(error = %error.message, "Could not store the upgraded password hash");
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error.message, "Could not upgrade the password hash");
                }
            }
        }
        let st = self.state.read().await;
        match outcome {
            Login::Session(token, session) => Ok(json!({
                "token": token,
                "user": user_json(&st.config.accounts, &session),
            })),
            Login::SecondStep(name) => {
                if !asks_for_code {
                    tracing::info!(username = %name, "Password right, but this client cannot ask for the two-step code");
                    return Err(RpcError {
                        code: TWO_STEP_REQUIRED,
                        message: accounts::SECOND_STEP_NEEDED.into(),
                        data: Some(json!({"two_step": true})),
                    });
                }
                // Made after any hash upgrade: it is bound to the stored salt.
                let challenge = st
                    .config
                    .accounts
                    .user(&name)
                    .and_then(|user| st.sessions.start_challenge(user))
                    .ok_or_else(|| RpcError::internal("Could not start the sign-in"))?;
                tracing::info!(username = %name, "Password right; waiting for the two-step code");
                Ok(json!({"two_step": {
                    "challenge": challenge,
                    "expires_in": accounts::CHALLENGE_TTL.as_secs(),
                }}))
            }
        }
    }

    /// `auth.login_code`, the code step of every two-step sign-in (local,
    /// directory or single sign-on). Its outcome is the sign-in's one audit
    /// entry, by `caller`; the first step wrote none. Nothing is recorded
    /// while sign-in is off.
    async fn login_code(&self, params: &Value, caller: &Caller) -> Result<Value, RpcError> {
        let (sessions, audit) = {
            let st = self.state.read().await;
            (Arc::clone(&st.sessions), Arc::clone(&st.audit))
        };
        // Whom the challenge is for, read first: a wrong code can end it.
        let first = params["challenge"]
            .as_str()
            .and_then(|challenge| sessions.challenge_audit(challenge));
        let outcome = self.check_login_code(params).await;
        audit_code_step(&audit, caller, first, &outcome);
        outcome.map_err(|(_, error)| error)
    }

    /// `auth.login_code`'s check: a session for a right code.
    async fn check_login_code(&self, params: &Value) -> Result<Value, Refused> {
        let (accounts, sessions, key_path) = {
            let st = self.state.read().await;
            (
                st.config.accounts.clone(),
                Arc::clone(&st.sessions),
                two_step::key_path(&st.config_path),
            )
        };
        // Sign-in is off: nothing to sign in to, nothing recorded.
        let invalid = |error: RpcError| (accounts.enabled.then_some(INVALID_REQUEST), error);
        let challenge = text(params, "challenge").map_err(invalid)?;
        let code = text(params, "code").map_err(invalid)?;
        if !accounts.enabled {
            return Err((None, RpcError::invalid_params("Sign-in is not turned on")));
        }
        let challenge_ended = || (Some(CHALLENGE_INVALID), start_again(START_AGAIN));
        let user = sessions
            .challenge_user(&accounts, challenge)
            .and_then(|name| Owner::of(&accounts, &name))
            .ok_or_else(challenge_ended)?;
        let key = user.username.to_lowercase();
        // Taken before the code is checked, so codes sent at once cannot get
        // past the lockout or the challenge's tries.
        let attempt = sessions
            .attempt(&key)
            .map_err(|message| (Some("locked_out"), RpcError::invalid_params(message)))?
            .on_challenge(challenge)
            .ok_or_else(challenge_ended)?;
        let proof = self
            .check_code(&key_path, &user, code, true)
            .await
            .map_err(|error| (Some("code_not_checked"), error))?;
        let spent = match &proof {
            None => false,
            Some(proof) => {
                let name = user.username.clone();
                match self.change(|accounts| spend(accounts, &name, proof)).await {
                    Ok(()) => true,
                    // Used already: as good as wrong.
                    Err(error) if error.code == -32602 => false,
                    // Not saved: no session (fail closed).
                    Err(error) => return Err((Some("not_saved"), error)),
                }
            }
        };
        let Some(proof) = proof.filter(|_| spent) else {
            tracing::warn!(username = %user.username, "Wrong two-step code");
            let error = if attempt.failed() {
                start_again(LAST_WRONG_CODE)
            } else {
                RpcError::invalid_params(WRONG_CODE)
            };
            return Err((Some("wrong_code"), error));
        };
        if !sessions.finish_challenge(challenge) {
            return Err(challenge_ended());
        }
        drop(attempt);
        sessions.clear_failures(&key);
        let st = self.state.read().await;
        let (token, session) = if user.oidc {
            let current = st
                .config
                .accounts
                .oidc_user(&user.username)
                .filter(|_| st.config.accounts.oidc_active())
                .ok_or_else(challenge_ended)?;
            sessions.start_oidc_session(current)
        } else if user.saml {
            let current = st
                .config
                .accounts
                .saml_user(&user.username)
                .filter(|_| st.config.accounts.saml_active())
                .ok_or_else(challenge_ended)?;
            sessions.start_saml_session(current)
        } else if user.is_directory() {
            let current = st
                .config
                .accounts
                .directory_user(&user.username)
                .filter(|_| st.config.accounts.directory_active())
                .ok_or_else(challenge_ended)?;
            sessions.start_directory_session(current)
        } else {
            let current = st
                .config
                .accounts
                .user(&user.username)
                .ok_or_else(challenge_ended)?;
            sessions.start_session(current)
        }
        .map_err(|error| (Some("session_not_started"), RpcError::internal(error)))?;
        tracing::info!(username = %user.username, with = proof.kind(), "Two-step sign-in passed");
        Ok(json!({"token": token, "user": user_json(&st.config.accounts, &session)}))
    }

    async fn two_step_begin(&self, params: &Value) -> Result<Value, RpcError> {
        let (user, sessions, _) = self.signed_in(params).await?;
        // A single sign-on user has no password here: a recent sign-in
        // with the provider stands for it.
        let password = if user.sso() {
            self.recently_signed_in(params).await?;
            None
        } else {
            Some(text(params, "password")?.to_owned())
        };
        if user.two_step.is_some() {
            return Err(RpcError::invalid_params(
                "Two-step sign-in is already on for your account",
            ));
        }
        if user.is_directory()
            && self
                .state
                .read()
                .await
                .config
                .accounts
                .directory
                .trust_directory_mfa
        {
            return Err(RpcError::invalid_params(directory::MFA_TRUSTED));
        }
        let key = user.username.to_lowercase();
        let attempt = sessions.attempt(&key).map_err(RpcError::invalid_params)?;
        if let Some(password) = password {
            if !self.password_is_right(&user, password).await? {
                attempt.failed();
                tracing::warn!(username = %user.username, "Wrong password for two-step sign-in setup");
                return Err(RpcError::invalid_params("The password is wrong"));
            }
        }
        drop(attempt);
        let secret = two_step::new_secret()
            .ok_or_else(|| RpcError::internal("No random numbers from the system"))?;
        let base32 = two_step::secret_base32(&secret);
        let uri = zeroize::Zeroizing::new(two_step::otpauth_uri(&user.username, &base32));
        let qr = two_step::qr_svg(&uri)
            .ok_or_else(|| RpcError::internal("Could not draw the QR code"))?;
        sessions.begin_enrolment(&user.username, secret);
        tracing::info!(username = %user.username, "Two-step sign-in setup started");
        Ok(json!({
            "secret": base32.as_str(),
            "uri": uri.as_str(),
            "qr_svg": qr,
            "expires_in": accounts::ENROL_TTL.as_secs(),
        }))
    }

    async fn two_step_confirm(&self, params: &Value) -> Result<Value, RpcError> {
        let (user, sessions, key_path) = self.signed_in(params).await?;
        let code = text(params, "code")?;
        if user.two_step.is_some() {
            return Err(RpcError::invalid_params(
                "Two-step sign-in is already on for your account",
            ));
        }
        let key = user.username.to_lowercase();
        let attempt = sessions.attempt(&key).map_err(RpcError::invalid_params)?;
        let secret = sessions
            .enrolment(&user.username)
            .ok_or_else(|| RpcError::invalid_params("The setup took too long; start again."))?;
        let step = match two_step::classify(code) {
            Code::Totp(code) => two_step::match_step(&secret, &code, (self.clock)(), 0),
            _ => None,
        };
        let Some(step) = step else {
            attempt.failed();
            tracing::warn!(username = %user.username, "Wrong code confirming two-step sign-in");
            return Err(RpcError::invalid_params(
                "wrong code; check that the clocks of this computer and your phone are right",
            ));
        };
        let sealed = two_step::load_or_create_key(&key_path)
            .map_err(|error| {
                tracing::error!(kind = ?error.kind(), "Could not create or read the two-step sign-in key");
                RpcError::internal("Could not store the two-step sign-in key")
            })
            .and_then(|k| {
                two_step::seal(&k, &user.username, &secret)
                    .ok_or_else(|| RpcError::internal("Could not seal the two-step secret"))
            })?;
        let (codes, hashes) = tokio::task::spawn_blocking(two_step::new_recovery_codes)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| RpcError::internal("Could not make recovery codes"))?;
        let name = user.username.clone();
        self.change(move |accounts| {
            let stored = two_step_slot(accounts, &name)?;
            if stored.is_some() {
                return Err("Two-step sign-in is already on for your account".into());
            }
            // The code typed here cannot be used again to sign in.
            *stored = Some(TwoStep {
                secret: sealed,
                last_step: step,
                recovery: hashes,
            });
            Ok(())
        })
        .await?;
        sessions.end_two_step(&user.username);
        tracing::info!(username = %user.username, "Two-step sign-in turned on");
        Ok(json!({"recovery_codes": codes}))
    }

    async fn two_step_recovery_codes(&self, params: &Value) -> Result<Value, RpcError> {
        let (user, sessions, key_path) = self.signed_in(params).await?;
        let code = text(params, "code")?;
        if user.two_step.is_none() {
            return Err(RpcError::invalid_params(IS_OFF));
        }
        if matches!(two_step::classify(code), Code::Recovery(_)) {
            return Err(RpcError::invalid_params(
                "Enter the current code from your authenticator app",
            ));
        }
        let key = user.username.to_lowercase();
        let attempt = sessions.attempt(&key).map_err(RpcError::invalid_params)?;
        let Some(proof) = self.check_code(&key_path, &user, code, false).await? else {
            attempt.failed();
            tracing::warn!(username = %user.username, "Wrong code for new recovery codes");
            return Err(RpcError::invalid_params(WRONG_CODE));
        };
        let (codes, hashes) = tokio::task::spawn_blocking(two_step::new_recovery_codes)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| RpcError::internal("Could not make recovery codes"))?;
        let name = user.username.clone();
        self.change(move |accounts| {
            spend(accounts, &name, &proof)?;
            if let Some(two_step) = two_step_slot(accounts, &name)?.as_mut() {
                two_step.recovery = hashes;
            }
            Ok(())
        })
        .await?;
        tracing::info!(username = %user.username, "New recovery codes made; the old ones no longer work");
        Ok(json!({"recovery_codes": codes}))
    }

    async fn two_step_disable(&self, params: &Value) -> Result<Value, RpcError> {
        let (user, sessions, key_path) = self.signed_in(params).await?;
        let password = if user.sso() {
            self.recently_signed_in(params).await?;
            None
        } else {
            Some(text(params, "password")?.to_owned())
        };
        let code = text(params, "code")?;
        if user.two_step.is_none() {
            return Err(RpcError::invalid_params(IS_OFF));
        }
        let key = user.username.to_lowercase();
        let attempt = sessions.attempt(&key).map_err(RpcError::invalid_params)?;
        if let Some(password) = password {
            if !self.password_is_right(&user, password).await? {
                attempt.failed();
                tracing::warn!(username = %user.username, "Wrong password turning two-step sign-in off");
                return Err(RpcError::invalid_params("The password is wrong"));
            }
        }
        let Some(proof) = self.check_code(&key_path, &user, code, true).await? else {
            attempt.failed();
            tracing::warn!(username = %user.username, "Wrong code turning two-step sign-in off");
            return Err(RpcError::invalid_params(WRONG_CODE));
        };
        let name = user.username.clone();
        self.change(move |accounts| {
            spend(accounts, &name, &proof)?;
            *two_step_slot(accounts, &name)? = None;
            Ok(())
        })
        .await?;
        sessions.end_two_step(&user.username);
        tracing::info!(username = %user.username, "Two-step sign-in turned off");
        Ok(json!({}))
    }

    async fn change_password(&self, params: &Value) -> Result<Value, RpcError> {
        let token = text(params, "token")?.to_owned();
        let current = text(params, "current")?.to_owned();
        let new = text(params, "new")?.to_owned();
        if let Some(problem) = accounts::password_problem(&new) {
            return Err(RpcError::invalid_params(problem));
        }
        let (session, stored) = {
            let st = self.state.read().await;
            let session = st
                .sessions
                .session(&st.config.accounts, &token)
                .ok_or_else(|| RpcError::invalid_params("Sign in again first"))?;
            if session.source() == Source::Directory {
                return Err(RpcError::invalid_params(directory::CHANGE_IN_DIRECTORY));
            }
            if session.source() == Source::Oidc {
                return Err(RpcError::invalid_params(oidc_methods::CHANGE_WITH_PROVIDER));
            }
            if session.source() == Source::Saml {
                return Err(RpcError::invalid_params(saml_methods::CHANGE_WITH_IDP));
            }
            let stored = st
                .config
                .accounts
                .user(&session.username)
                .map(|u| u.password.clone())
                .ok_or_else(|| RpcError::invalid_params("Sign in again first"))?;
            (session, stored)
        };
        let ok = tokio::task::spawn_blocking(move || stored.verify(&current))
            .await
            .unwrap_or(false);
        if !ok {
            return Err(RpcError::invalid_params("The current password is wrong"));
        }
        let password = hash(new).await?;
        let username = session.username.clone();
        self.change(move |accounts| {
            let user = accounts
                .users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(&username))
                .ok_or("user not found")?;
            user.password = password;
            Ok(())
        })
        .await?;
        let sessions = Arc::clone(&self.state.read().await.sessions);
        sessions.end_user(&session.username);
        tracing::info!(username = %session.username, "Password changed");
        Ok(json!({}))
    }

    async fn set_user(&self, params: &Value) -> Result<Value, RpcError> {
        let username = text(params, "username")?.trim().to_owned();
        let role: Role = serde_json::from_value(params["role"].clone())
            .map_err(|_| RpcError::invalid_params("Choose a role: viewer, operator or admin"))?;
        let cameras: Vec<String> = match &params["cameras"] {
            Value::Null => Vec::new(),
            value => serde_json::from_value(value.clone())
                .map_err(|_| RpcError::invalid_params("'cameras' must be a list of camera ids"))?,
        };
        let password = match params["password"].as_str() {
            Some(password) if !password.is_empty() => {
                if let Some(problem) = accounts::password_problem(password) {
                    return Err(RpcError::invalid_params(problem));
                }
                Some(hash(password.to_owned()).await?)
            }
            _ => None,
        };
        let changed_password = password.is_some();
        let name = username.clone();
        self.change(move |accounts| {
            match accounts
                .users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(&name))
            {
                Some(user) => {
                    user.role = role;
                    user.cameras = cameras;
                    if let Some(password) = password {
                        user.password = password;
                    }
                }
                None => accounts.users.push(LocalUser {
                    username: name,
                    role,
                    cameras,
                    password: password.ok_or("a new user needs a password")?,
                    two_step: None,
                }),
            }
            Ok(())
        })
        .await?;
        if changed_password {
            Arc::clone(&self.state.read().await.sessions).end_user(&username);
        }
        tracing::info!(username = %username, role = role.label(), "Account saved");
        Ok(Self::view(&self.state.read().await.config.accounts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::pipeline::hwaccel::HwAccelKind;

    fn handler() -> (AccountsHandler, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("nw-accounts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            dir.join("config.json"),
            HwAccelKind::Software,
        )));
        (AccountsHandler::new(state), dir)
    }

    async fn call(h: &AccountsHandler, method: &str, params: Value) -> Result<Value, RpcError> {
        h.dispatch(method, &params).await
    }

    fn message(error: &RpcError) -> String {
        error.message.clone()
    }

    #[tokio::test]
    async fn a_password_stored_with_fewer_rounds_is_upgraded_at_sign_in() {
        let (h, dir) = handler();
        call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap();
        // Make her stored hash an old one (210,000 rounds).
        {
            let mut st = h.state.write().await;
            let salt = [3_u8; 16];
            let engine = base64::engine::general_purpose::STANDARD_NO_PAD;
            let mut out = [0_u8; 32];
            ring::pbkdf2::derive(
                ring::pbkdf2::PBKDF2_HMAC_SHA256,
                std::num::NonZeroU32::new(210_000).unwrap(),
                &salt,
                b"long-enough-1",
                &mut out,
            );
            let old = PasswordHash {
                salt: base64::Engine::encode(&engine, salt),
                hash: base64::Engine::encode(&engine, out),
                iterations: 210_000,
            };
            st.config.accounts.users[0].password = old;
            st.config.accounts.enabled = true;
        }
        // A wrong password changes nothing.
        let _ = call(
            &h,
            "auth.login",
            json!({"username": "ann", "password": "wrong-password"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            h.state.read().await.config.accounts.users[0]
                .password
                .iterations,
            210_000
        );
        let login = call(
            &h,
            "auth.login",
            json!({"username": "ann", "password": "long-enough-1"}),
        )
        .await
        .unwrap();
        assert!(login["token"].is_string());
        let st = h.state.read().await;
        let stored = &st.config.accounts.users[0].password;
        assert_eq!(stored.iterations, 600_000);
        assert!(stored.verify("long-enough-1"), "the new hash still opens");
        drop(st);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn users_are_added_changed_and_removed_without_exposing_hashes() {
        let (h, dir) = handler();
        let view = call(&h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(view["enabled"], false);
        assert_eq!(view["users"], json!([]));

        // A new user needs a role, a valid password and a valid name.
        let e = call(&h, "accounts.set_user", json!({"username": "ann"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Choose a role"));
        let e = call(&h, "accounts.set_user", json!({"role": "admin"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("username"));
        let e = call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "cameras": 5}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("list of camera ids"));
        let e = call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "short"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("at least"));
        let e = call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("needs a password"));
        let e = call(
            &h,
            "accounts.set_user",
            json!({"username": "bad name!", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("invalid or taken"));

        let view = call(
            &h,
            "accounts.set_user",
            json!({"username": " ann ", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap();
        assert_eq!(view["users"][0]["username"], "ann");
        assert!(view["users"][0].get("password").is_none());
        let saved = std::fs::read_to_string(dir.join("config.json")).unwrap();
        assert!(saved.contains("\"ann\""));

        // Editing keeps the password when none is given and applies the role.
        let view = call(
            &h,
            "accounts.set_user",
            json!({"username": "ANN", "role": "admin", "cameras": ["c1"], "password": ""}),
        )
        .await
        .unwrap();
        assert_eq!(view["users"].as_array().unwrap().len(), 1);
        assert_eq!(
            view["users"][0]["cameras"],
            json!([]),
            "admins see every camera"
        );

        call(
            &h,
            "accounts.set_user",
            json!({"username": "bob", "role": "viewer", "cameras": ["c1"], "password": "another-pass-2"}),
        )
        .await
        .unwrap();
        let view = call(&h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(view["users"][1]["cameras"], json!(["c1"]));
        let e = call(&h, "accounts.remove_user", json!({"username": "zed"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("user not found"));
        let e = call(&h, "accounts.remove_user", json!({}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Missing 'username'"));
        let view = call(&h, "accounts.remove_user", json!({"username": "BOB"}))
            .await
            .unwrap();
        assert_eq!(view["users"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sign_in_needs_an_admin_and_sessions_follow_the_user() {
        let (h, dir) = handler();
        let e = call(&h, "accounts.set_enabled", json!({}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Missing 'enabled'"));
        let e = call(&h, "accounts.set_enabled", json!({"enabled": true}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("at least one admin"));
        let e = call(
            &h,
            "auth.login",
            json!({"username": "ann", "password": "long-enough-1"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("not turned on"));

        call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap();
        let on = call(&h, "accounts.set_enabled", json!({"enabled": true}))
            .await
            .unwrap();
        assert_eq!(on["enabled"], true);

        let e = call(&h, "auth.login", json!({"username": "ann"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Missing 'password'"));
        let e = call(
            &h,
            "auth.login",
            json!({"username": "ann", "password": "wrong-password"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("wrong user name or password"));
        let login = call(
            &h,
            "auth.login",
            json!({"username": "Ann", "password": "long-enough-1"}),
        )
        .await
        .unwrap();
        let token = login["token"].as_str().unwrap().to_owned();
        assert_eq!(login["user"]["role"], "admin");

        let status = call(&h, "auth.status", json!({"token": token}))
            .await
            .unwrap();
        assert_eq!(status["enabled"], true);
        assert_eq!(status["user"]["username"], "ann");
        let status = call(&h, "auth.status", json!({})).await.unwrap();
        assert!(status["user"].is_null());

        // Changing a password checks the current one and signs sessions out.
        let e = call(
            &h,
            "auth.change_password",
            json!({"token": token, "current": "long-enough-1", "new": "short"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("at least"));
        let e = call(
            &h,
            "auth.change_password",
            json!({"token": "nope", "current": "long-enough-1", "new": "brand-new-pass"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("Sign in again"));
        let e = call(
            &h,
            "auth.change_password",
            json!({"token": token, "current": "not-it-at-all", "new": "brand-new-pass"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("current password is wrong"));
        call(
            &h,
            "auth.change_password",
            json!({"token": token, "current": "long-enough-1", "new": "brand-new-pass"}),
        )
        .await
        .unwrap();
        let status = call(&h, "auth.status", json!({"token": token}))
            .await
            .unwrap();
        assert!(status["user"].is_null(), "the old session ended");
        let login = call(
            &h,
            "auth.login",
            json!({"username": "ann", "password": "brand-new-pass"}),
        )
        .await
        .unwrap();
        let token = login["token"].as_str().unwrap().to_owned();

        // The last admin cannot be removed while sign-in is on.
        let e = call(&h, "accounts.remove_user", json!({"username": "ann"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("at least one admin"));
        assert_eq!(
            call(&h, "auth.logout", json!({"token": token}))
                .await
                .unwrap(),
            json!({})
        );
        assert_eq!(call(&h, "auth.logout", json!({})).await.unwrap(), json!({}));
        let status = call(&h, "auth.status", json!({"token": token}))
            .await
            .unwrap();
        assert!(status["user"].is_null());
        let e = call(&h, "accounts.nope", json!({})).await.unwrap_err();
        assert_eq!(e.code, -32601);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_save_leaves_the_accounts_unchanged() {
        let (h, dir) = handler();
        // The config path's parent is a file, so saving cannot succeed.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        h.state.write().await.config_path = blocker.join("config.json");
        let e = call(
            &h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, -32603);
        let view = call(&h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(view["users"], json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    // --- two-step sign-in ---------------------------------------------------

    use std::sync::atomic::{AtomicU64, Ordering};

    const T0: u64 = 1_800_000_000;

    struct TwoStepRig {
        h: Arc<AccountsHandler>,
        dir: std::path::PathBuf,
        now: Arc<AtomicU64>,
    }

    impl TwoStepRig {
        /// Admin "ann" and viewer "bob", sign-in on, the clock at `T0`.
        async fn new() -> Self {
            let (h, dir) = handler();
            let now = Arc::new(AtomicU64::new(T0));
            let clock = Arc::clone(&now);
            let h = h.with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
            for (name, role) in [("ann", "admin"), ("bob", "viewer")] {
                call(
                    &h,
                    "accounts.set_user",
                    json!({"username": name, "role": role, "password": format!("{name}-password")}),
                )
                .await
                .unwrap();
            }
            call(&h, "accounts.set_enabled", json!({"enabled": true}))
                .await
                .unwrap();
            Self {
                h: Arc::new(h),
                dir,
                now,
            }
        }

        fn now(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        /// Move to the next time step.
        fn tick(&self) {
            self.now.fetch_add(30, Ordering::SeqCst);
        }

        async fn token(&self, name: &str) -> String {
            let login = call(
                &self.h,
                "auth.login",
                json!({"username": name, "password": format!("{name}-password")}),
            )
            .await
            .unwrap();
            login["token"].as_str().unwrap().to_owned()
        }

        async fn challenge(&self, name: &str) -> String {
            let reply = call(
                &self.h,
                "auth.login",
                json!({"username": name, "password": format!("{name}-password"), "two_step": true}),
            )
            .await
            .unwrap();
            assert!(reply.get("token").is_none(), "{reply}");
            assert_eq!(reply["two_step"]["expires_in"], 300);
            reply["two_step"]["challenge"].as_str().unwrap().to_owned()
        }

        async fn code(&self, challenge: &str, code: &str) -> Result<Value, RpcError> {
            call(
                &self.h,
                "auth.login_code",
                json!({"challenge": challenge, "code": code}),
            )
            .await
        }

        /// Turn two-step sign-in on for `name`: their secret, base32 secret
        /// and recovery codes.
        async fn enrol(&self, name: &str) -> (Vec<u8>, String, Vec<String>) {
            let token = self.token(name).await;
            let begun = call(
                &self.h,
                "auth.two_step_begin",
                json!({"token": token, "password": format!("{name}-password")}),
            )
            .await
            .unwrap();
            let base32 = begun["secret"].as_str().unwrap().to_owned();
            let secret =
                base32::decode(base32::Alphabet::Rfc4648 { padding: false }, &base32).unwrap();
            let confirmed = call(
                &self.h,
                "auth.two_step_confirm",
                json!({"token": token, "code": totp(&secret, self.now())}),
            )
            .await
            .unwrap();
            let codes = confirmed["recovery_codes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap().to_owned())
                .collect();
            self.tick();
            (secret, base32, codes)
        }

        fn key_path(&self) -> std::path::PathBuf {
            self.dir.join("accounts").join("two-step.key")
        }

        fn done(self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn totp(secret: &[u8], at: u64) -> String {
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 0, 30, secret.to_vec())
            .unwrap()
            .generate(at)
    }

    #[tokio::test]
    async fn two_step_is_off_until_a_user_turns_it_on() {
        let rig = TwoStepRig::new().await;
        let view = call(&rig.h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(view["users"][0]["two_step"], false);
        // Users without it sign in as before, with or without the flag.
        for flag in [json!(null), json!(true)] {
            let login = call(
                &rig.h,
                "auth.login",
                json!({"username": "bob", "password": "bob-password", "two_step": flag}),
            )
            .await
            .unwrap();
            assert!(login["token"].is_string());
            assert_eq!(login["user"]["two_step"], false);
        }
        assert!(!rig.key_path().exists(), "no key file until someone enrols");
        let saved = std::fs::read_to_string(rig.dir.join("config.json")).unwrap();
        assert!(!saved.contains("two_step"));
        rig.enrol("ann").await;
        let view = call(&rig.h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(
            (
                view["users"][0]["two_step"].clone(),
                view["users"][1]["two_step"].clone()
            ),
            (json!(true), json!(false))
        );
        assert!(rig.key_path().exists());
        rig.done();
    }

    #[tokio::test]
    async fn the_secret_is_returned_only_before_enrolment() {
        let rig = TwoStepRig::new().await;
        let token = rig.token("ann").await;
        let begun = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": token, "password": "ann-password"}),
        )
        .await
        .unwrap();
        let base32 = begun["secret"].as_str().unwrap().to_owned();
        assert_eq!(base32.len(), 32, "160 bits");
        assert_eq!(
            begun["uri"],
            format!("otpauth://totp/NeuroWatch:ann?secret={base32}&issuer=NeuroWatch&algorithm=SHA1&digits=6&period=30")
        );
        assert!(begun["qr_svg"].as_str().unwrap().contains("<svg"));
        assert_eq!(begun["expires_in"], 600);
        let secret = base32::decode(base32::Alphabet::Rfc4648 { padding: false }, &base32).unwrap();
        call(
            &rig.h,
            "auth.two_step_confirm",
            json!({"token": token, "code": totp(&secret, T0)}),
        )
        .await
        .unwrap();
        rig.tick();
        let e = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": token, "password": "ann-password"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("already on"));
        let challenge = rig.challenge("ann").await;
        let login = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap();
        let status = call(&rig.h, "auth.status", json!({"token": login["token"]}))
            .await
            .unwrap();
        assert_eq!(status["user"]["two_step"], true);
        assert_eq!(status["user"]["recovery_codes_left"], 10);
        let accounts = call(&rig.h, "accounts.get", json!({})).await.unwrap();
        let saved = std::fs::read_to_string(rig.dir.join("config.json")).unwrap();
        assert!(
            saved.contains("\"two_step\""),
            "sealed in the configuration"
        );
        assert!(!saved.contains(&base32), "only sealed");
        for shown in [accounts.to_string(), status.to_string(), login.to_string()] {
            assert!(!shown.contains(&base32), "{shown}");
            for field in ["\"secret\"", "\"nonce\"", "\"data\"", "\"recovery\""] {
                assert!(!shown.contains(field), "{field} in {shown}");
            }
        }
        rig.done();
    }

    #[tokio::test]
    async fn a_password_alone_never_signs_in_a_two_step_user() {
        let rig = TwoStepRig::new().await;
        rig.enrol("ann").await;
        let old = call(
            &rig.h,
            "auth.login",
            json!({"username": "ann", "password": "ann-password"}),
        )
        .await
        .unwrap_err();
        let challenge = rig.challenge("ann").await;
        for value in [old.message.clone(), challenge.clone()] {
            let status = call(&rig.h, "auth.status", json!({"token": value}))
                .await
                .unwrap();
            assert!(status["user"].is_null());
        }
        // A wrong password gets no challenge either.
        let e = call(
            &rig.h,
            "auth.login",
            json!({"username": "ann", "password": "not-it", "two_step": true}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("wrong user name or password"));
        rig.done();
    }

    #[tokio::test]
    async fn an_old_client_gets_a_clear_second_step_error() {
        let rig = TwoStepRig::new().await;
        rig.enrol("ann").await;
        let e = call(
            &rig.h,
            "auth.login",
            json!({"username": "ann", "password": "ann-password"}),
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, TWO_STEP_REQUIRED);
        assert_eq!(e.data, Some(json!({"two_step": true})));
        assert!(message(&e).contains("two-step sign-in") && message(&e).contains("authenticator"));
        let st = rig.h.state.read().await;
        assert!(
            st.sessions
                .challenge_user(&st.config.accounts, "")
                .is_none()
                && st.sessions.enrolment("ann").is_none()
        );
        drop(st);
        // Nothing changes for a user without two-step sign-in.
        assert!(rig.token("bob").await.len() == 64);
        rig.done();
    }

    #[tokio::test]
    async fn a_challenge_is_single_use_and_bound_to_its_user() {
        let rig = TwoStepRig::new().await;
        let (ann_secret, _, _) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        let login = rig
            .code(&challenge, &totp(&ann_secret, rig.now()))
            .await
            .unwrap();
        assert_eq!(login["user"]["username"], "ann");
        assert!(login["token"].is_string());
        rig.tick();
        let e = rig
            .code(&challenge, &totp(&ann_secret, rig.now()))
            .await
            .unwrap_err();
        assert_eq!(e.data, Some(json!({"restart": true})), "used up");
        // Bob's code does not pass Ann's challenge.
        let (bob_secret, _, _) = rig.enrol("bob").await;
        let challenge = rig.challenge("ann").await;
        let e = rig
            .code(&challenge, &totp(&bob_secret, rig.now()))
            .await
            .unwrap_err();
        assert_eq!(message(&e), "wrong code");
        let e = rig.code("not-a-challenge", "123456").await.unwrap_err();
        assert!(message(&e).contains("start again"));
        rig.done();
    }

    #[tokio::test]
    async fn a_challenge_dies_after_three_wrong_codes_or_five_minutes() {
        let rig = TwoStepRig::new().await;
        let (secret, _, _) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        let wrong = format!(
            "{:06}",
            (totp(&secret, rig.now()).parse::<u32>().unwrap() + 1) % 1_000_000
        );
        for _ in 0..2 {
            let e = rig.code(&challenge, &wrong).await.unwrap_err();
            assert_eq!((message(&e).as_str(), e.data), ("wrong code", None));
        }
        let e = rig.code(&challenge, "not a code").await.unwrap_err();
        assert_eq!(e.data, Some(json!({"restart": true})));
        assert!(message(&e).contains("clocks"));
        let e = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap_err();
        assert!(
            message(&e).contains("start again"),
            "the right code is too late"
        );
        // Five minutes.
        let challenge = rig.challenge("ann").await;
        rig.h.state.read().await.sessions.expire_pending_for_test();
        let e = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("took too long"));
        rig.done();
    }

    #[tokio::test]
    async fn a_password_change_or_reset_ends_pending_challenges() {
        let rig = TwoStepRig::new().await;
        let (secret, _, _) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        call(
            &rig.h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "ann-password2"}),
        )
        .await
        .unwrap();
        let e = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("start again"));
        call(
            &rig.h,
            "accounts.set_user",
            json!({"username": "ann", "role": "admin", "password": "ann-password"}),
        )
        .await
        .unwrap();
        let challenge = rig.challenge("ann").await;
        call(
            &rig.h,
            "accounts.reset_two_step",
            json!({"username": "ANN"}),
        )
        .await
        .unwrap();
        let e = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("start again"));
        rig.done();
    }

    #[tokio::test]
    async fn an_accepted_code_is_refused_again() {
        let rig = TwoStepRig::new().await;
        let (secret, _, _) = rig.enrol("ann").await;
        // The code typed at enrolment (step T0) cannot sign in.
        let challenge = rig.challenge("ann").await;
        let e = rig.code(&challenge, &totp(&secret, T0)).await.unwrap_err();
        assert_eq!(message(&e), "wrong code");
        // A code signs in once.
        let now = rig.now();
        rig.code(&challenge, &totp(&secret, now)).await.unwrap();
        let challenge = rig.challenge("ann").await;
        let e = rig.code(&challenge, &totp(&secret, now)).await.unwrap_err();
        assert_eq!(message(&e), "wrong code");
        // A later step, then an earlier one still inside the window.
        rig.tick();
        rig.code(&challenge, &totp(&secret, rig.now() + 30))
            .await
            .unwrap();
        let challenge = rig.challenge("ann").await;
        let e = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap_err();
        assert_eq!(message(&e), "wrong code");
        // After a restart (new sessions, the saved configuration).
        let config = AppConfig::load_or_default(&rig.dir.join("config.json")).unwrap();
        let restarted = AccountsHandler::new(Arc::new(RwLock::new(AppState::new(
            config,
            rig.dir.join("config.json"),
            HwAccelKind::Software,
        ))));
        let clock = Arc::clone(&rig.now);
        let restarted = restarted.with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        let reply = call(
            &restarted,
            "auth.login",
            json!({"username": "ann", "password": "ann-password", "two_step": true}),
        )
        .await
        .unwrap();
        let e = call(
            &restarted,
            "auth.login_code",
            json!({"challenge": reply["two_step"]["challenge"], "code": totp(&secret, rig.now() + 30)}),
        )
        .await
        .unwrap_err();
        assert_eq!(message(&e), "wrong code");
        rig.done();
    }

    #[tokio::test]
    async fn a_recovery_code_signs_in_once() {
        let rig = TwoStepRig::new().await;
        let (_, _, codes) = rig.enrol("ann").await;
        assert_eq!(codes.len(), 10);
        let challenge = rig.challenge("ann").await;
        let login = rig
            .code(&challenge, &codes[3].to_lowercase())
            .await
            .unwrap();
        assert_eq!(login["user"]["recovery_codes_left"], 9);
        let challenge = rig.challenge("ann").await;
        let e = rig.code(&challenge, &codes[3]).await.unwrap_err();
        assert_eq!(message(&e), "wrong code", "used up");
        rig.code(&challenge, &codes[4]).await.unwrap();
        rig.done();
    }

    #[tokio::test]
    async fn new_recovery_codes_need_a_code_and_void_the_old_set() {
        let rig = TwoStepRig::new().await;
        let (secret, _, old) = rig.enrol("ann").await;
        let token = rig.token("bob").await;
        let e = call(
            &rig.h,
            "auth.two_step_recovery_codes",
            json!({"token": token, "code": "123456"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("off"));
        let challenge = rig.challenge("ann").await;
        let token = rig.code(&challenge, &old[0]).await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let e = call(
            &rig.h,
            "auth.two_step_recovery_codes",
            json!({"token": token, "code": old[1]}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("authenticator app"));
        let fresh = call(
            &rig.h,
            "auth.two_step_recovery_codes",
            json!({"token": token, "code": totp(&secret, rig.now())}),
        )
        .await
        .unwrap()["recovery_codes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(fresh.len(), 10);
        assert!(fresh.iter().all(|c| !old.contains(c)));
        rig.tick();
        let challenge = rig.challenge("ann").await;
        assert_eq!(
            message(&rig.code(&challenge, &old[1]).await.unwrap_err()),
            "wrong code"
        );
        rig.code(&challenge, &fresh[0]).await.unwrap();
        rig.done();
    }

    #[tokio::test]
    async fn account_endpoints_count_wrong_codes() {
        let rig = TwoStepRig::new().await;
        let (_, _, codes) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        let token = rig.code(&challenge, &codes[0]).await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        for _ in 0..3 {
            let e = call(
                &rig.h,
                "auth.two_step_recovery_codes",
                json!({"token": token, "code": "000000"}),
            )
            .await
            .unwrap_err();
            assert_eq!(message(&e), "wrong code");
        }
        for _ in 0..2 {
            let e = call(
                &rig.h,
                "auth.two_step_disable",
                json!({"token": token, "password": "nope-nope", "code": codes[1]}),
            )
            .await
            .unwrap_err();
            assert!(message(&e).contains("password is wrong"));
        }
        // Five failures: the name waits, the right recovery code included.
        let e = call(
            &rig.h,
            "auth.two_step_disable",
            json!({"token": token, "password": "ann-password", "code": codes[1]}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("wait"), "{}", message(&e));
        let e = call(
            &rig.h,
            "auth.login",
            json!({"username": "ann", "password": "ann-password", "two_step": true}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("wait"));
        // Bob is not affected; a wrong password in setup counts for him.
        let bob = rig.token("bob").await;
        let e = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": bob, "password": "nope-nope"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("password is wrong"));
        let st = rig.h.state.read().await;
        assert!(st.sessions.wait_for("bob").is_ok());
        drop(st);
        rig.done();
    }

    /// `method` with each of `params` at the same moment, one task each as
    /// separate connections would be.
    async fn at_once(
        h: &Arc<AccountsHandler>,
        method: &str,
        params: Vec<Value>,
    ) -> Vec<Result<Value, RpcError>> {
        let barrier = Arc::new(tokio::sync::Barrier::new(params.len()));
        let tasks: Vec<_> = params
            .into_iter()
            .map(|params| {
                let (h, barrier, method) = (Arc::clone(h), Arc::clone(&barrier), method.to_owned());
                tokio::spawn(async move {
                    barrier.wait().await;
                    call(&h, &method, params).await
                })
            })
            .collect();
        let mut replies = Vec::new();
        for task in tasks {
            replies.push(task.await.unwrap());
        }
        replies
    }

    /// How many of `replies` come from a code that was checked and wrong;
    /// every other one must be a refusal to check it.
    fn checked(replies: &[Result<Value, RpcError>]) -> usize {
        replies
            .iter()
            .filter(|reply| {
                let m = message(reply.as_ref().unwrap_err());
                let wrong = m == "wrong code" || m.contains("clocks");
                assert!(
                    wrong || m.contains("start again") || m.starts_with("too many wrong attempts"),
                    "{m}"
                );
                wrong
            })
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn codes_sent_at_once_cannot_get_past_the_lockout() {
        let rig = TwoStepRig::new().await;
        let (secret, _, codes) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        let token = rig.code(&challenge, &codes[0]).await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let now = rig.now();
        let right: Vec<String> = [now - 30, now, now + 30]
            .iter()
            .map(|t| totp(&secret, *t))
            .collect();
        let wrong: Vec<String> = (0..1_000)
            .map(|n| format!("{n:06}"))
            .filter(|c| !right.contains(c))
            .take(200)
            .collect();
        let sessions = Arc::clone(&rig.h.state.read().await.sessions);
        // One challenge: no more than its three tries.
        let challenge = rig.challenge("ann").await;
        let replies = at_once(
            &rig.h,
            "auth.login_code",
            wrong
                .iter()
                .map(|c| json!({"challenge": challenge, "code": c}))
                .collect(),
        )
        .await;
        let n = checked(&replies);
        assert!((1..=3).contains(&n), "{n} codes checked on one challenge");
        // Four failures on the name: one more code, then it waits.
        sessions.clear_failures("ann");
        for _ in 0..4 {
            sessions.record_failure("ann");
        }
        let challenge = rig.challenge("ann").await;
        let replies = at_once(
            &rig.h,
            "auth.login_code",
            wrong
                .iter()
                .map(|c| json!({"challenge": challenge, "code": c}))
                .collect(),
        )
        .await;
        assert_eq!(checked(&replies), 1);
        assert!(sessions.wait_for("ann").is_err());
        // Turning it off with the password: five codes, then the name waits.
        sessions.clear_failures("ann");
        let replies = at_once(
            &rig.h,
            "auth.two_step_disable",
            wrong
                .iter()
                .map(|c| json!({"token": token, "password": "ann-password", "code": c}))
                .collect(),
        )
        .await;
        assert_eq!(checked(&replies), 5);
        assert!(sessions.wait_for("ann").is_err());
        // Once the name may try again, a right code works as before.
        sessions.clear_failures("ann");
        let challenge = rig.challenge("ann").await;
        rig.code(&challenge, &right[1]).await.unwrap();
        let st = rig.h.state.read().await;
        assert!(st.config.accounts.user("ann").unwrap().two_step.is_some());
        drop(st);
        rig.done();
    }

    #[tokio::test]
    async fn turning_it_off_needs_the_password_and_a_code() {
        let rig = TwoStepRig::new().await;
        let (secret, _, _) = rig.enrol("ann").await;
        let challenge = rig.challenge("ann").await;
        let token = rig
            .code(&challenge, &totp(&secret, rig.now()))
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        rig.tick();
        let e = call(
            &rig.h,
            "auth.two_step_disable",
            json!({"token": token, "password": "ann-password"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("Missing 'code'"));
        call(
            &rig.h,
            "auth.two_step_disable",
            json!({"token": token, "password": "ann-password", "code": totp(&secret, rig.now())}),
        )
        .await
        .unwrap();
        let status = call(&rig.h, "auth.status", json!({"token": token}))
            .await
            .unwrap();
        assert_eq!(status["user"]["two_step"], false);
        assert!(
            rig.token("ann").await.len() == 64,
            "the password alone again"
        );
        rig.done();
    }

    #[tokio::test]
    async fn a_missing_or_changed_key_fails_closed_for_that_user_only() {
        let rig = TwoStepRig::new().await;
        let (ann_secret, _, ann_codes) = rig.enrol("ann").await;
        std::fs::remove_file(rig.key_path()).unwrap();
        let challenge = rig.challenge("ann").await;
        let e = rig
            .code(&challenge, &totp(&ann_secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Ask an admin to reset two-step sign-in"));
        assert_eq!(e.data, None, "not counted as a wrong code");
        // Bob enrols under a new key; Ann's secret still does not open.
        let (bob_secret, _, _) = rig.enrol("bob").await;
        let e = rig
            .code(&challenge, &totp(&ann_secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Ask an admin"));
        let bob = rig.challenge("bob").await;
        rig.code(&bob, &totp(&bob_secret, rig.now())).await.unwrap();
        // Recovery codes do not need the key.
        rig.code(&challenge, &ann_codes[0]).await.unwrap();
        // A key replaced with other bytes: the same refusal.
        std::fs::remove_file(rig.key_path()).unwrap();
        two_step::load_or_create_key(&rig.key_path()).unwrap();
        rig.tick();
        let bob = rig.challenge("bob").await;
        let e = rig
            .code(&bob, &totp(&bob_secret, rig.now()))
            .await
            .unwrap_err();
        assert!(message(&e).contains("Ask an admin"));
        // The admin reset brings the password-only sign-in back.
        call(
            &rig.h,
            "accounts.reset_two_step",
            json!({"username": "bob"}),
        )
        .await
        .unwrap();
        assert_eq!(rig.token("bob").await.len(), 64);
        rig.done();
    }

    #[tokio::test]
    async fn admin_reset_turns_it_off_and_last_admin_rules_hold() {
        let rig = TwoStepRig::new().await;
        rig.enrol("ann").await;
        let e = call(
            &rig.h,
            "accounts.reset_two_step",
            json!({"username": "zed"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("user not found"));
        // An admin may reset their own.
        let view = call(
            &rig.h,
            "accounts.reset_two_step",
            json!({"username": "ann"}),
        )
        .await
        .unwrap();
        assert_eq!(view["enabled"], true);
        assert_eq!(view["users"][0]["two_step"], false);
        let e = call(&rig.h, "accounts.remove_user", json!({"username": "ann"}))
            .await
            .unwrap_err();
        assert!(message(&e).contains("at least one admin"));
        let e = call(
            &rig.h,
            "accounts.set_user",
            json!({"username": "ann", "role": "viewer"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("at least one admin"));
        rig.done();
    }

    #[tokio::test]
    async fn set_user_keeps_two_step() {
        let rig = TwoStepRig::new().await;
        rig.enrol("bob").await;
        let view = call(
            &rig.h,
            "accounts.set_user",
            json!({"username": "bob", "role": "operator", "cameras": ["c1"]}),
        )
        .await
        .unwrap();
        assert_eq!(view["users"][1]["two_step"], true);
        let view = call(
            &rig.h,
            "accounts.set_user",
            json!({"username": "bob", "role": "operator", "password": "bob-password2"}),
        )
        .await
        .unwrap();
        assert_eq!(
            view["users"][1]["two_step"], true,
            "a new password keeps it"
        );
        rig.done();
    }

    #[tokio::test]
    async fn enrolment_needs_a_valid_code() {
        let rig = TwoStepRig::new().await;
        let token = rig.token("ann").await;
        let e = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": "forged", "password": "ann-password"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("Sign in again"));
        let e = call(
            &rig.h,
            "auth.two_step_confirm",
            json!({"token": token, "code": "123456"}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("start again"), "nothing begun");
        let begun = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": token, "password": "ann-password"}),
        )
        .await
        .unwrap();
        let secret = base32::decode(
            base32::Alphabet::Rfc4648 { padding: false },
            begun["secret"].as_str().unwrap(),
        )
        .unwrap();
        for wrong in [totp(&secret, T0 + 90), "abcdef".into()] {
            let e = call(
                &rig.h,
                "auth.two_step_confirm",
                json!({"token": token, "code": wrong}),
            )
            .await
            .unwrap_err();
            assert!(message(&e).contains("wrong code"));
        }
        let view = call(&rig.h, "accounts.get", json!({})).await.unwrap();
        assert_eq!(view["users"][0]["two_step"], false, "still off");
        assert_eq!(rig.token("ann").await.len(), 64);
        rig.done();
    }

    #[tokio::test]
    async fn a_pending_secret_expires_and_never_signs_in() {
        let rig = TwoStepRig::new().await;
        // Bob has two-step sign-in; Ann only begins setting it up.
        let (bob_secret, _, _) = rig.enrol("bob").await;
        let token = rig.token("ann").await;
        let begun = call(
            &rig.h,
            "auth.two_step_begin",
            json!({"token": token, "password": "ann-password"}),
        )
        .await
        .unwrap();
        let pending = base32::decode(
            base32::Alphabet::Rfc4648 { padding: false },
            begun["secret"].as_str().unwrap(),
        )
        .unwrap();
        // Signing in as Ann still needs only her password.
        assert_eq!(rig.token("ann").await.len(), 64);
        let bob = rig.challenge("bob").await;
        let e = rig
            .code(&bob, &totp(&pending, rig.now()))
            .await
            .unwrap_err();
        assert_eq!(message(&e), "wrong code");
        rig.code(&bob, &totp(&bob_secret, rig.now())).await.unwrap();
        rig.h.state.read().await.sessions.expire_pending_for_test();
        let e = call(
            &rig.h,
            "auth.two_step_confirm",
            json!({"token": token, "code": totp(&pending, rig.now())}),
        )
        .await
        .unwrap_err();
        assert!(message(&e).contains("took too long; start again"));
        rig.done();
    }
}
