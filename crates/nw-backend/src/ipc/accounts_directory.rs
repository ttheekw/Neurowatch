//! Directory sign-in methods of the accounts handler: signing in with a
//! directory account, and the admin's directory settings
//! ([`crate::accounts::directory`]).
//!
//! A directory sign-in is refused with the same message as a wrong local
//! password whatever the reason that concerns the user (unknown name, wrong
//! password, account turned off, no mapped group), and each such refusal
//! counts toward the same lockout as local sign-ins. A directory that cannot
//! be asked is said to be unavailable instead, and is not counted against
//! the user. The audit log records the actual reason.

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::{text, user_json, AccountsHandler, Owner, TWO_STEP_REQUIRED};
use crate::accounts::directory::{
    self as dir, secret, DirectoryAccount, DirectoryConfig, DirectoryUser, Grant,
};
use crate::accounts::{self, AccountsConfig, Sessions};
use crate::audit::{Action, Caller, NewEntry};

/// The answer to every refused directory sign-in, as for local accounts.
const WRONG_CREDENTIALS: &str = "wrong user name or password";
/// The directory could not be asked.
const UNAVAILABLE: &str = "Directory sign-in is not available right now. Try again, or sign in \
     with a local account.";
pub(super) const MFA_TRUSTED: &str = "This recorder trusts your directory's own sign-in checks, \
     so two-step sign-in is not set up here for directory accounts.";
pub(super) const CHANGE_IN_DIRECTORY: &str =
    "Directory accounts change their password in the directory, not here.";
const ENTER_AGAIN: &str = "Enter the service account password again: the directory address, \
     its security or the bind DN changed.";
/// The longest service account password accepted.
const MAX_BIND_PASSWORD: usize = 1024;

/// What `auth.status` says about directory sign-in to anyone: whether it is
/// on and its name, never an address, DN or secret.
pub(super) fn status(accounts: &AccountsConfig) -> Value {
    if accounts.directory_active() {
        json!({
            "enabled": true,
            "label": accounts.directory.label,
            "local_fallback": true,
        })
    } else {
        json!({"enabled": false, "local_fallback": true})
    }
}

/// Keep `account` as directory user `name` with `grant`. A new user over
/// the limit replaces the first one kept who has no two-step sign-in and
/// is not signed in.
fn remember(
    accounts: &mut AccountsConfig,
    name: &str,
    account: &DirectoryAccount,
    grant: &Grant,
    signed_in: &[String],
) -> Result<(), String> {
    if let Some(user) = accounts
        .directory_users
        .iter_mut()
        .find(|u| u.username.eq_ignore_ascii_case(name))
    {
        user.dn.clone_from(&account.dn);
        user.role = grant.role;
        user.cameras.clone_from(&grant.cameras);
        return Ok(());
    }
    if accounts.directory_users.len() >= dir::MAX_DIRECTORY_USERS {
        let idle = accounts
            .directory_users
            .iter()
            .position(|u| u.two_step.is_none() && !signed_in.contains(&u.username.to_lowercase()))
            .ok_or("This recorder keeps too many directory users; remove some under Users")?;
        accounts.directory_users.remove(idle);
    }
    accounts.directory_users.push(DirectoryUser {
        username: name.to_lowercase(),
        dn: account.dn.clone(),
        role: grant.role,
        cameras: grant.cameras.clone(),
        two_step: None,
    });
    Ok(())
}

/// Whether `user`'s stored record already says `account` and `grant`.
fn unchanged(user: Option<&DirectoryUser>, account: &DirectoryAccount, grant: &Grant) -> bool {
    user.is_some_and(|u| u.dn == account.dn && u.role == grant.role && u.cameras == grant.cameras)
}

/// A service account password from a request: none when empty.
fn new_bind_password(changes: &Value) -> Result<Option<Zeroizing<String>>, RpcError> {
    match changes.get("bind_password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(password)) if password.is_empty() => Ok(None),
        Some(Value::String(password)) => {
            if password.len() > MAX_BIND_PASSWORD || password.chars().any(char::is_control) {
                return Err(RpcError::invalid_params(
                    "The service account password is too long or has control characters",
                ));
            }
            Ok(Some(Zeroizing::new(password.clone())))
        }
        Some(_) => Err(RpcError::invalid_params("'bind_password' must be text")),
    }
}

/// The names of the settings that differ (never their values: the audit
/// log only says what was changed).
fn changed_fields(before: &DirectoryConfig, after: &DirectoryConfig) -> Vec<String> {
    let (before, after) = (before.view(), after.view());
    let mut fields: Vec<String> = after
        .as_object()
        .map(|after_fields| {
            after_fields
                .iter()
                .filter(|(key, value)| before.get(key.as_str()) != Some(value))
                .map(|(key, _)| key.clone())
                .collect()
        })
        .unwrap_or_default();
    fields.sort();
    fields
}

/// A directory sign-in's audit entry: its details on success, else why it
/// was refused.
fn audit_sign_in(
    audit: &crate::audit::AuditLog,
    caller: &Caller,
    target: &str,
    outcome: Result<Value, &str>,
) {
    match outcome {
        Ok(details) => {
            let who = Caller {
                actor: target.to_owned(),
                source: caller.source.clone(),
                label: None,
            };
            audit.record(NewEntry::new(&who, Action::SignInOk, target, details, true));
        }
        Err(reason) => {
            let who = Caller {
                actor: "unknown".into(),
                source: caller.source.clone(),
                label: None,
            };
            audit.record(NewEntry::new(
                &who,
                Action::SignInFailed,
                target,
                json!({"method": "ldap", "reason": reason}),
                false,
            ));
        }
    }
}

impl AccountsHandler {
    /// `auth.login` with a directory account.
    pub(super) async fn login_directory(
        &self,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        let typed = text(params, "username")?.trim().to_owned();
        let password = Zeroizing::new(text(params, "password")?.to_owned());
        let asks_for_code = params["two_step"].as_bool().unwrap_or(false);
        let (accounts, sessions, audit, key_path) = {
            let st = self.state.read().await;
            (
                st.config.accounts.clone(),
                Arc::clone(&st.sessions),
                Arc::clone(&st.audit),
                secret::key_path(&st.config_path),
            )
        };
        // Sign-in is off: nothing to sign in to (not audited, as for local).
        if !accounts.enabled {
            return Err(RpcError::invalid_params("Sign-in is not turned on"));
        }
        let target = if dir::valid_typed_name(&typed) {
            dir::qualified(&typed)
        } else {
            "[invalid name]".to_owned()
        };
        let refuse = |reason: &str, message: &str| {
            audit_sign_in(&audit, caller, &target, Err(reason));
            RpcError::invalid_params(message)
        };
        if !accounts.directory.enabled {
            return Err(refuse(
                "directory_off",
                "Directory sign-in is not turned on; use a local account",
            ));
        }
        let key = Sessions::directory_failure_key(&accounts, &typed);
        let attempt = match sessions.attempt(&key) {
            Ok(attempt) => attempt,
            Err(message) => return Err(refuse("locked_out", &message)),
        };
        // An empty password is never sent: an empty LDAP bind is anonymous.
        if password.is_empty() || !dir::valid_typed_name(&typed) {
            attempt.failed();
            let reason = if password.is_empty() {
                "empty_password"
            } else {
                "invalid_request"
            };
            return Err(refuse(reason, WRONG_CREDENTIALS));
        }
        let bind_password =
            match secret::open_stored(&key_path, accounts.directory.bind_password.as_ref()) {
                Ok(password) => password,
                Err(error) => {
                    tracing::error!(%error, "Directory sign-in cannot use the service account");
                    return Err(refuse("directory_settings", UNAVAILABLE));
                }
            };
        let found = self
            .directory
            .authenticate(&accounts.directory, &bind_password, &typed, &password)
            .await;
        drop(bind_password);
        drop(password);
        let account = match found {
            Ok(account) => account,
            Err(error) if error.is_transient() => {
                // Says nothing about the user: not counted.
                drop(attempt);
                tracing::warn!(%error, "Directory sign-in could not be checked");
                return Err(refuse(error.reason(), UNAVAILABLE));
            }
            Err(error) => {
                attempt.failed();
                tracing::warn!(username = %target, reason = error.reason(), "Directory sign-in refused");
                return Err(refuse(error.reason(), WRONG_CREDENTIALS));
            }
        };
        let Some(grant) = dir::resolve(&accounts.directory.mappings, &account.groups) else {
            attempt.failed();
            tracing::warn!(username = %target, "Directory sign-in refused: no mapped group");
            return Err(refuse("no_mapped_group", WRONG_CREDENTIALS));
        };
        let name = dir::qualified(&account.login);
        // Made, or brought up to date, at every sign-in.
        if !unchanged(accounts.directory_user(&name), &account, &grant) {
            let signed_in = sessions.directory_signed_in();
            let saved = self
                .change(|accounts| remember(accounts, &name, &account, &grant, &signed_in))
                .await;
            if let Err(error) = saved {
                tracing::warn!(username = %name, error = %error.message, "Directory user not stored");
                return Err(refuse("not_saved", &error.message));
            }
        }
        drop(attempt);
        let st = self.state.read().await;
        let user = st
            .config
            .accounts
            .directory_user(&name)
            .ok_or_else(|| RpcError::internal("Could not start the sign-in"))?;
        // NeuroWatch's own second step, unless the directory's is trusted.
        if user.two_step.is_some() && !st.config.accounts.directory.trust_directory_mfa {
            if !asks_for_code {
                tracing::info!(username = %name, "Password right, but this client cannot ask for the two-step code");
                audit_sign_in(&audit, caller, &name, Err("second_step_not_supported"));
                return Err(RpcError {
                    code: TWO_STEP_REQUIRED,
                    message: accounts::SECOND_STEP_NEEDED.into(),
                    data: Some(json!({"two_step": true})),
                });
            }
            let challenge = st
                .sessions
                .start_directory_challenge(user)
                .ok_or_else(|| RpcError::internal("Could not start the sign-in"))?;
            tracing::info!(username = %name, "Directory password right; waiting for the two-step code");
            audit_sign_in(
                &audit,
                caller,
                &name,
                Ok(json!({"method": "ldap", "second_step": true})),
            );
            return Ok(json!({"two_step": {
                "challenge": challenge,
                "expires_in": accounts::CHALLENGE_TTL.as_secs(),
            }}));
        }
        let (token, session) = st
            .sessions
            .start_directory_session(user)
            .map_err(RpcError::internal)?;
        // Only their own counter: the one shared by names never seen here
        // is not reset by someone else's right password.
        st.sessions.clear_failures(&name);
        audit_sign_in(&audit, caller, &name, Ok(json!({"method": "ldap"})));
        Ok(json!({"token": token, "user": user_json(&st.config.accounts, &session)}))
    }

    /// Whether `password` is `user`'s: a local user's stored one, or a
    /// directory user's as the directory says now. `Err` when the directory
    /// cannot be asked.
    pub(super) async fn password_is_right(
        &self,
        user: &Owner,
        password: String,
    ) -> Result<bool, RpcError> {
        let password = Zeroizing::new(password);
        if let Some(stored) = &user.password {
            return Ok(super::verify(stored.clone(), password.to_string()).await);
        }
        if password.is_empty() {
            return Ok(false);
        }
        let (config, key_path) = {
            let st = self.state.read().await;
            (
                st.config.accounts.directory.clone(),
                secret::key_path(&st.config_path),
            )
        };
        let bind_password = secret::open_stored(&key_path, config.bind_password.as_ref())
            .map_err(|_| RpcError::invalid_params(UNAVAILABLE))?;
        let login = user.username.get(dir::PREFIX.len()..).unwrap_or_default();
        match self
            .directory
            .authenticate(&config, &bind_password, login, &password)
            .await
        {
            // Still the same directory account.
            Ok(account) => Ok(dir::qualified(&account.login) == user.username),
            Err(error) if error.is_transient() => {
                tracing::warn!(%error, "Directory password could not be checked");
                Err(RpcError::invalid_params(UNAVAILABLE))
            }
            Err(_) => Ok(false),
        }
    }

    /// `accounts.set_directory`: save directory settings. A new service
    /// account password is sealed with this recorder's key; without one the
    /// stored password stays, unless it would now go to another server or
    /// account.
    pub(super) async fn set_directory(
        &self,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        let changes = params
            .get("directory")
            .filter(|v| v.is_object())
            .ok_or_else(|| RpcError::invalid_params("Missing 'directory'"))?;
        let new_password = new_bind_password(changes)?;
        let (before, key_path, audit, sessions) = {
            let st = self.state.read().await;
            (
                st.config.accounts.directory.clone(),
                secret::key_path(&st.config_path),
                Arc::clone(&st.audit),
                Arc::clone(&st.sessions),
            )
        };
        let sealed = match &new_password {
            Some(password) => Some(secret::seal(&key_path, password).map_err(RpcError::internal)?),
            None => None,
        };
        drop(new_password);
        let saved = self
            .change(|accounts| {
                let current = &accounts.directory;
                let mut next = current.with_changes(changes)?;
                match sealed {
                    Some(sealed) => next.bind_password = Some(sealed),
                    None if next.bind_password.is_some()
                        && current.password_goes_elsewhere(&next) =>
                    {
                        return Err(ENTER_AGAIN.into());
                    }
                    None => {}
                }
                accounts.directory = next;
                Ok(())
            })
            .await;
        let target = "accounts.directory";
        if let Err(error) = saved {
            audit.record(NewEntry::new(
                caller,
                Action::DirectorySettingsChanged,
                target,
                json!({"error": error.message}),
                false,
            ));
            return Err(error);
        }
        let st = self.state.read().await;
        let after = &st.config.accounts.directory;
        let mut changed = changed_fields(&before, after);
        if before.bind_password != after.bind_password
            && !changed.iter().any(|f| f == "has_bind_password")
        {
            changed.push("bind_password".into());
            changed.sort();
        }
        if !st.config.accounts.directory_active() {
            sessions.end_directory_sessions();
        }
        tracing::info!(enabled = after.enabled, changed = ?changed, "Directory sign-in settings saved");
        audit.record(NewEntry::new(
            caller,
            Action::DirectorySettingsChanged,
            target,
            json!({"changed": changed, "enabled": after.enabled}),
            true,
        ));
        Ok(json!({"directory": after.view()}))
    }

    /// `accounts.test_directory`: connect with the saved settings, or the
    /// ones in the request, sign in as the service account and, given a
    /// name, look that user up. Nothing is saved and no session starts.
    pub(super) async fn test_directory(&self, params: &Value) -> Result<Value, RpcError> {
        let empty = json!({});
        let changes = params
            .get("directory")
            .filter(|v| !v.is_null())
            .unwrap_or(&empty);
        if !changes.is_object() {
            return Err(RpcError::invalid_params("'directory' must be an object"));
        }
        let typed = params["username"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if typed.is_some_and(|name| !dir::valid_typed_name(name)) {
            return Err(RpcError::invalid_params("That is not a user name"));
        }
        let new_password = new_bind_password(changes)?;
        let (current, key_path) = {
            let st = self.state.read().await;
            (
                st.config.accounts.directory.clone(),
                secret::key_path(&st.config_path),
            )
        };
        let config = current
            .with_changes(changes)
            .map_err(RpcError::invalid_params)?;
        // Checked for form only: a test need not have mappings yet.
        DirectoryConfig {
            enabled: false,
            ..config.clone()
        }
        .validate()
        .map_err(RpcError::invalid_params)?;
        if config.url.trim().is_empty() {
            return Err(RpcError::invalid_params("Enter the directory address"));
        }
        let bind_password = match new_password {
            Some(password) => password,
            None if current.password_goes_elsewhere(&config) => {
                return Err(RpcError::invalid_params(ENTER_AGAIN));
            }
            None => match secret::open_stored(&key_path, current.bind_password.as_ref()) {
                Ok(password) => password,
                Err(error) => return Ok(json!({"ok": false, "error": error})),
            },
        };
        let Some(typed) = typed else {
            return Ok(match self.directory.probe(&config, &bind_password).await {
                Ok(()) => json!({"ok": true}),
                Err(error) => {
                    json!({"ok": false, "error": error.to_string(), "reason": error.reason()})
                }
            });
        };
        match self.directory.lookup(&config, &bind_password, typed).await {
            Ok(account) => {
                let grant = dir::resolve(&config.mappings, &account.groups);
                Ok(json!({
                    "ok": true,
                    "user": {
                        "dn": account.dn,
                        "login": account.login,
                        "username": dir::qualified(&account.login),
                        "groups": account.groups,
                        "disabled": account.disabled,
                        "role": grant.as_ref().map(|g| g.role),
                        "cameras": grant.map(|g| g.cameras).unwrap_or_default(),
                    },
                }))
            }
            Err(error) => {
                Ok(json!({"ok": false, "error": error.to_string(), "reason": error.reason()}))
            }
        }
    }
}

#[cfg(test)]
#[path = "accounts_directory_tests.rs"]
mod tests;
