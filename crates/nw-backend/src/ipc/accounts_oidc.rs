//! Single sign-on methods of the accounts handler: signing in through the
//! system browser, and the admin's single sign-on settings
//! ([`crate::accounts::oidc`]).
//!
//! A sign-in runs in three requests: `auth.oidc_begin` starts the loopback
//! listener and gives the app the address to open in the browser and a flow
//! ID; the app polls `auth.oidc_poll` with it until the browser came back
//! (or `auth.oidc_cancel`s it). The provider's answer is checked when the
//! browser comes back, and the browser is told how it went. Every outcome is
//! in the audit log with its reason; the tokens never are.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;
use zeroize::Zeroizing;

use super::{text, user_json, AccountsHandler};
use crate::accounts::directory::Grant;
use crate::accounts::oidc::flow::{Flows, Secrets, FLOW_TTL};
use crate::accounts::oidc::provider::OidcClient;
use crate::accounts::oidc::{self, loopback, secret, Identity, OidcConfig, OidcError, OidcUser};
use crate::accounts::{self, AccountsConfig};
use crate::app_state::AppState;
use crate::audit::{Action, AuditLog, Caller, NewEntry};

/// The sign-in could not be checked with the provider.
const UNAVAILABLE: &str = "Single sign-on is not available right now. Try again, or sign in \
     with a local account.";
pub(super) const CHANGE_WITH_PROVIDER: &str =
    "Single sign-on accounts change their password with their sign-in provider, not here.";
const ENTER_AGAIN: &str =
    "Enter the client secret again: the issuer address or the client ID changed.";
/// A single sign-on user sets up or turns off two-step sign-in only this
/// soon after signing in (they have no password here to prove it is them).
pub(super) const REAUTH_WINDOW: Duration = Duration::from_secs(10 * 60);
pub(super) const SIGN_IN_AGAIN: &str =
    "For your safety, sign out and sign in again with single sign-on first: two-step sign-in \
     can be changed within 10 minutes of signing in.";
/// The audit log's target when the user is not known yet.
const UNKNOWN: &str = "[unknown]";
const NOT_RECOGNISED: &str = "This sign-in page is out of date or was already used. Go back to \
     NeuroWatch and start the sign-in again.";

/// What `auth.status` says about single sign-on to anyone: whether it is on
/// and the provider's name, never an address, client or secret.
pub(super) fn status(accounts: &AccountsConfig) -> Value {
    if accounts.oidc_active() {
        json!({"enabled": true, "label": accounts.oidc.display_label()})
    } else {
        json!({"enabled": false})
    }
}

/// Apply `edit` to a copy of the accounts; keep it only if valid and saved.
pub(super) async fn change_accounts(
    state: &RwLock<AppState>,
    edit: impl FnOnce(&mut AccountsConfig) -> Result<(), String>,
) -> Result<(), RpcError> {
    let mut st = state.write().await;
    let mut next = st.config.accounts.clone();
    edit(&mut next).map_err(RpcError::invalid_params)?;
    next.validate().map_err(RpcError::invalid_params)?;
    let previous = std::mem::replace(&mut st.config.accounts, next);
    if let Err(error) = st.save_config() {
        st.config.accounts = previous;
        return Err(RpcError::internal(error.to_string()));
    }
    Ok(())
}

fn name_taken(name: &str) -> String {
    format!(
        "Another single sign-on account already has the name '{name}' on this recorder. Ask an \
         admin to remove the old one under Users & Permissions."
    )
}

/// Keep `identity` (of `issuer`) with `grant`. The same person (issuer and
/// subject) keeps their record and name; a new person gets one, unless
/// their name belongs to someone else at the same provider (a record from
/// a provider no longer used makes way). Over the limit, the first record
/// with no two-step sign-in and no session makes room. Returns the name.
fn remember(
    accounts: &mut AccountsConfig,
    issuer: &str,
    identity: &Identity,
    grant: &Grant,
    signed_in: &[String],
) -> Result<String, String> {
    if let Some(user) = accounts
        .oidc_users
        .iter_mut()
        .find(|u| u.issuer == issuer && u.subject == identity.subject)
    {
        user.role = grant.role;
        user.cameras.clone_from(&grant.cameras);
        user.display_name.clone_from(&identity.display_name);
        user.email.clone_from(&identity.email);
        return Ok(user.username.clone());
    }
    if let Some(index) = accounts
        .oidc_users
        .iter()
        .position(|u| u.username.eq_ignore_ascii_case(&identity.username))
    {
        if accounts
            .oidc_users
            .get(index)
            .is_some_and(|u| u.issuer == issuer)
        {
            return Err(name_taken(&identity.username));
        }
        accounts.oidc_users.remove(index);
    }
    if accounts.oidc_users.len() >= oidc::MAX_OIDC_USERS {
        let idle = accounts
            .oidc_users
            .iter()
            .position(|u| u.two_step.is_none() && !signed_in.contains(&u.username.to_lowercase()))
            .ok_or("This recorder keeps too many single sign-on users; remove some under Users")?;
        accounts.oidc_users.remove(idle);
    }
    accounts.oidc_users.push(OidcUser {
        username: identity.username.to_lowercase(),
        issuer: issuer.to_owned(),
        subject: identity.subject.clone(),
        display_name: identity.display_name.clone(),
        email: identity.email.clone(),
        role: grant.role,
        cameras: grant.cameras.clone(),
        two_step: None,
    });
    Ok(identity.username.to_lowercase())
}

/// Whether `accounts` already keeps `identity` of `issuer` with `grant`.
fn unchanged(accounts: &AccountsConfig, issuer: &str, identity: &Identity, grant: &Grant) -> bool {
    accounts.oidc_users.iter().any(|u| {
        u.issuer == issuer
            && u.subject == identity.subject
            && u.role == grant.role
            && u.cameras == grant.cameras
            && u.display_name == identity.display_name
            && u.email == identity.email
    })
}

fn audit_ok(audit: &AuditLog, caller: &Caller, target: &str, details: Value) {
    let who = Caller {
        actor: target.to_owned(),
        source: caller.source.clone(),
        label: None,
    };
    audit.record(NewEntry::new(&who, Action::SignInOk, target, details, true));
}

fn audit_failed(
    audit: &AuditLog,
    caller: &Caller,
    target: &str,
    reason: &str,
    extra: Option<&str>,
) {
    let who = Caller {
        actor: "unknown".into(),
        source: caller.source.clone(),
        label: None,
    };
    let details = match extra {
        Some(extra) => json!({"method": "oidc", "reason": reason, "provider_error": extra}),
        None => json!({"method": "oidc", "reason": reason}),
    };
    audit.record(NewEntry::new(
        &who,
        Action::SignInFailed,
        target,
        details,
        false,
    ));
}

/// An error code from the provider, safe to show and log.
fn error_code(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(64)
        .collect()
}

/// What the user is told when the provider failed them, by kind.
fn failure_message(error: &OidcError, label: &str) -> String {
    match error {
        OidcError::Revoked(_) => format!(
            "{label} did not accept this sign-in (it may have taken too long). Start the \
             sign-in again."
        ),
        OidcError::InvalidToken(_) => "The sign-in could not be verified. Try again; if it \
             keeps failing, ask an admin to check the single sign-on settings."
            .into(),
        _ => UNAVAILABLE.into(),
    }
}

/// What a sign-in needs after `auth.oidc_begin` answered: shared with the
/// loopback listener's task.
#[derive(Clone)]
pub(super) struct Sso {
    pub state: Arc<RwLock<AppState>>,
    pub client: Arc<OidcClient>,
    pub flows: Arc<Flows>,
}

impl Sso {
    /// Answer the browser's callback for `flow_id`.
    async fn callback(&self, flow_id: &str, pairs: Vec<(String, String)>) -> (u16, String) {
        let get = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let refused =
            |message: &str| (400, loopback::page("Sign-in not completed", message, false));
        let Some(state) = get("state") else {
            return refused(NOT_RECOGNISED);
        };
        // Only the callback with this sign-in's state goes on; others leave
        // it waiting.
        let Some(secrets) = self.flows.claim(flow_id, state) else {
            return refused(NOT_RECOGNISED);
        };
        let (label, audit) = {
            let st = self.state.read().await;
            (
                st.config.accounts.oidc.display_label().to_owned(),
                Arc::clone(&st.audit),
            )
        };
        if let Some(error) = get("error") {
            let code = error_code(error);
            let message = if code == "access_denied" {
                format!("The sign-in was cancelled or refused at {label}.")
            } else {
                format!("{label} could not sign you in ({code}).")
            };
            tracing::warn!(provider_error = %code, "Single sign-on refused by the provider");
            audit_failed(
                &audit,
                &secrets.caller,
                UNKNOWN,
                "provider_refused",
                Some(&code),
            );
            self.flows.finish(flow_id, Err(message.clone()));
            return refused(&message);
        }
        let Some(code) = get("code").filter(|c| !c.is_empty() && c.len() <= 4096) else {
            audit_failed(&audit, &secrets.caller, UNKNOWN, "invalid_callback", None);
            let message = format!("{label} sent the browser back without a sign-in.");
            self.flows.finish(flow_id, Err(message.clone()));
            return refused(&message);
        };
        let code = Zeroizing::new(code.to_owned());
        match self.sign_in(&secrets, &code).await {
            Ok(answer) => {
                if !self.flows.finish(flow_id, Ok(answer.clone())) {
                    // Cancelled in the app meanwhile: no session goes on.
                    if let Some(token) = answer.get("token").and_then(Value::as_str) {
                        Arc::clone(&self.state.read().await.sessions).logout(token);
                    }
                    return (
                        200,
                        loopback::page(
                            "Sign-in cancelled",
                            "The sign-in was cancelled in NeuroWatch. You can close this tab.",
                            false,
                        ),
                    );
                }
                let text = if answer.get("two_step").is_some() {
                    "Enter your two-step code in NeuroWatch to finish signing in. You can close \
                     this tab."
                } else {
                    "You are signed in to NeuroWatch. You can close this tab and go back to the app."
                };
                (200, loopback::page("Signed in to NeuroWatch", text, true))
            }
            Err(message) => {
                self.flows.finish(flow_id, Err(message.clone()));
                (200, loopback::page("Sign-in failed", &message, false))
            }
        }
    }

    /// Turn the provider's code into a session (or a two-step challenge),
    /// checking everything on the way. `Err`: what the user is told.
    async fn sign_in(&self, secrets: &Secrets, code: &str) -> Result<Value, String> {
        let (accounts, sessions, audit, key_path) = {
            let st = self.state.read().await;
            (
                st.config.accounts.clone(),
                Arc::clone(&st.sessions),
                Arc::clone(&st.audit),
                secret::key_path(&st.config_path),
            )
        };
        let caller = &secrets.caller;
        let fail = |target: &str, reason: &str, message: String| {
            audit_failed(&audit, caller, target, reason, None);
            message
        };
        if !accounts.oidc_active() {
            return Err(fail(
                UNKNOWN,
                "sso_off",
                "Single sign-on was turned off on this recorder. Sign in with a local account."
                    .into(),
            ));
        }
        let config = &accounts.oidc;
        let label = config.display_label().to_owned();
        let failed = |target: &str, error: &OidcError| {
            tracing::warn!(%error, reason = error.reason(), "Single sign-on failed");
            fail(target, error.reason(), failure_message(error, &label))
        };
        let client_secret = match secret::open_stored(&key_path, config.client_secret.as_ref()) {
            Ok(secret) => secret,
            Err(error) => return Err(failed(UNKNOWN, &OidcError::Settings(error))),
        };
        let discovery = self
            .client
            .discover(config, false)
            .await
            .map_err(|e| failed(UNKNOWN, &e))?;
        let tokens = self
            .client
            .exchange_code(
                config,
                &discovery,
                client_secret.as_ref().map(|s| s.as_str()),
                code,
                &secrets.verifier,
                &secrets.redirect_uri,
            )
            .await
            .map_err(|e| failed(UNKNOWN, &e))?;
        drop(client_secret);
        let Some(id_token) = tokens.id_token.as_deref() else {
            return Err(failed(
                UNKNOWN,
                &OidcError::InvalidToken("the provider gave no ID token".into()),
            ));
        };
        let mut claims = self
            .client
            .verify_id_token(config, &discovery, id_token, Some(&secrets.nonce), None)
            .await
            .map_err(|e| failed(UNKNOWN, &e))?;
        // The groups from UserInfo when the ID token has none.
        if oidc::claim(&claims, &config.groups_claim).is_none() && config.userinfo_groups {
            match self
                .client
                .userinfo(config, &discovery, &tokens.access_token)
                .await
            {
                Ok(Some(info)) => {
                    if info.get("sub") != claims.get("sub") {
                        return Err(failed(
                            UNKNOWN,
                            &OidcError::InvalidToken("UserInfo is about another user".into()),
                        ));
                    }
                    for (key, value) in info {
                        claims.entry(key).or_insert(value);
                    }
                }
                Ok(None) => {}
                Err(error) => return Err(failed(UNKNOWN, &error)),
            }
        }
        let identity = oidc::identity_of(config, &claims)
            .map_err(|e| failed(UNKNOWN, &OidcError::InvalidToken(e)))?;
        let Some(grant) = oidc::resolve(&config.mappings, &identity.groups) else {
            tracing::warn!(username = %identity.username, "Single sign-on refused: no mapped group");
            return Err(fail(
                &identity.username,
                "no_mapped_group",
                format!(
                    "Your {label} account is not allowed to use this recorder. Ask an admin to \
                     give one of your groups a role here."
                ),
            ));
        };
        let issuer = discovery.issuer.clone();
        // Made, or brought up to date, at every sign-in.
        let mut name = identity.username.clone();
        if !unchanged(&accounts, &issuer, &identity, &grant) {
            let signed_in = sessions.oidc_signed_in();
            let mut kept = None;
            let saved = change_accounts(&self.state, |accounts| {
                kept = Some(remember(accounts, &issuer, &identity, &grant, &signed_in)?);
                Ok(())
            })
            .await;
            if let Err(error) = saved {
                tracing::warn!(username = %identity.username, error = %error.message, "Single sign-on user not stored");
                let reason = if error.message.contains("already has the name") {
                    "name_taken"
                } else {
                    "not_saved"
                };
                return Err(fail(&identity.username, reason, error.message));
            }
            name = kept.unwrap_or(name);
        } else if let Some(user) = accounts
            .oidc_users
            .iter()
            .find(|u| u.issuer == issuer && u.subject == identity.subject)
        {
            name.clone_from(&user.username);
        }
        let now = Instant::now();
        sessions.oidc_signed_in_with(&name, tokens.tokens(now, None), now);
        let provider_mfa = oidc::amr_shows_mfa(&identity.amr);
        let st = self.state.read().await;
        let user = st
            .config
            .accounts
            .oidc_user(&name)
            .ok_or_else(|| "Could not start the sign-in".to_owned())?;
        let trusted = st.config.accounts.oidc.trust_provider_mfa && provider_mfa;
        // NeuroWatch's own second step, unless the provider's is trusted
        // and the ID token shows one. Not signed in yet, so no entry:
        // `auth.login_code` records the outcome, with these details.
        if user.two_step.is_some() && !trusted {
            let challenge = st
                .sessions
                .start_oidc_challenge(
                    user,
                    json!({"method": "oidc", "provider_mfa": provider_mfa}),
                )
                .ok_or_else(|| "Could not start the sign-in".to_owned())?;
            tracing::info!(username = %name, "Single sign-on passed; waiting for the two-step code");
            return Ok(json!({"two_step": {
                "challenge": challenge,
                "expires_in": accounts::CHALLENGE_TTL.as_secs(),
            }}));
        }
        let (token, session) = st.sessions.start_oidc_session(user)?;
        audit_ok(
            &audit,
            caller,
            &name,
            json!({"method": "oidc", "provider_mfa": provider_mfa}),
        );
        Ok(json!({"token": token, "user": user_json(&st.config.accounts, &session)}))
    }
}

/// A client secret from a request: none when empty.
fn new_client_secret(changes: &Value) -> Result<Option<Zeroizing<String>>, RpcError> {
    match changes.get("client_secret") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(secret)) if secret.is_empty() => Ok(None),
        Some(Value::String(secret)) => {
            if secret.len() > secret::MAX_SECRET || secret.chars().any(char::is_control) {
                return Err(RpcError::invalid_params(
                    "The client secret is too long or has control characters",
                ));
            }
            Ok(Some(Zeroizing::new(secret.clone())))
        }
        Some(_) => Err(RpcError::invalid_params("'client_secret' must be text")),
    }
}

/// The names of the settings that differ (never their values).
fn changed_fields(before: &OidcConfig, after: &OidcConfig) -> Vec<String> {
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

impl AccountsHandler {
    pub(super) fn sso(&self) -> Sso {
        Sso {
            state: Arc::clone(&self.state),
            client: Arc::clone(&self.oidc_client),
            flows: Arc::clone(&self.oidc_flows),
        }
    }

    /// `auth.oidc_begin`: start a sign-in in the browser.
    pub(super) async fn oidc_begin(&self, caller: &Caller) -> Result<Value, RpcError> {
        let (accounts, audit) = {
            let st = self.state.read().await;
            (st.config.accounts.clone(), Arc::clone(&st.audit))
        };
        if !accounts.enabled {
            return Err(RpcError::invalid_params("Sign-in is not turned on"));
        }
        if !accounts.oidc.enabled {
            return Err(RpcError::invalid_params(
                "Single sign-on is not turned on; use a local account",
            ));
        }
        let config = &accounts.oidc;
        let discovery = match self.oidc_client.discover(config, false).await {
            Ok(discovery) => discovery,
            Err(error) => {
                tracing::warn!(%error, "Single sign-on cannot start: the provider cannot be used");
                audit_failed(&audit, caller, UNKNOWN, error.reason(), None);
                return Err(RpcError::invalid_params(UNAVAILABLE));
            }
        };
        let (listener, redirect_uri) = loopback::bind().await.map_err(|error| {
            tracing::error!(%error, "Could not open the sign-in's loopback address");
            RpcError::internal("Could not start the sign-in")
        })?;
        let started = self
            .oidc_flows
            .start(redirect_uri.clone(), caller.clone())
            .ok_or_else(|| RpcError::internal("Could not start the sign-in"))?;
        let authorize_url = OidcClient::authorize_url(
            config,
            &discovery,
            &started.state,
            &started.nonce,
            &started.challenge,
            &redirect_uri,
        )
        .map_err(|error| {
            self.oidc_flows.cancel(&started.flow_id);
            tracing::warn!(%error, "Single sign-on cannot start");
            RpcError::invalid_params(UNAVAILABLE)
        })?;
        let sso = self.sso();
        let flow_id = started.flow_id.clone();
        let deadline = tokio::time::Instant::now() + FLOW_TTL;
        let task = tokio::spawn({
            let flows = Arc::clone(&sso.flows);
            let id = flow_id.clone();
            async move {
                let waiting = {
                    let id = id.clone();
                    move || flows.waiting(&id)
                };
                loopback::serve(listener, deadline, waiting, move |pairs| {
                    let sso = sso.clone();
                    let id = id.clone();
                    async move { sso.callback(&id, pairs).await }
                })
                .await;
            }
        });
        self.oidc_flows.set_task(&flow_id, task.abort_handle());
        tracing::info!("Single sign-on started; waiting for the browser");
        Ok(json!({
            "flow_id": flow_id,
            "authorize_url": authorize_url,
            "expires_in_secs": FLOW_TTL.as_secs(),
            "label": config.display_label(),
        }))
    }

    /// `auth.oidc_poll`: how a sign-in is going.
    pub(super) fn oidc_poll(&self, params: &Value) -> Result<Value, RpcError> {
        let flow_id = text(params, "flow_id")?;
        Ok(self.oidc_flows.poll(flow_id))
    }

    /// `auth.oidc_cancel`: stop a sign-in and its listener.
    pub(super) fn oidc_cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let flow_id = text(params, "flow_id")?;
        let cancelled = self.oidc_flows.cancel(flow_id);
        if cancelled {
            tracing::info!("Single sign-on cancelled in the app");
        }
        Ok(json!({"cancelled": cancelled}))
    }

    /// `accounts.oidc.get`: the settings, never the client secret.
    pub(super) async fn oidc_get(&self) -> Value {
        let st = self.state.read().await;
        json!({"oidc": st.config.accounts.oidc.view()})
    }

    /// `accounts.oidc.set`: save single sign-on settings. A new client
    /// secret is sealed with this recorder's key; without one the stored
    /// secret stays, unless it would now go to another provider or client
    /// (`clear_client_secret` removes it: a public client).
    pub(super) async fn oidc_set(
        &self,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        let changes = params
            .get("oidc")
            .filter(|v| v.is_object())
            .ok_or_else(|| RpcError::invalid_params("Missing 'oidc'"))?;
        let new_secret = new_client_secret(changes)?;
        let clear = match changes.get("clear_client_secret") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(clear)) => *clear,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "'clear_client_secret' must be true or false",
                ))
            }
        };
        if clear && new_secret.is_some() {
            return Err(RpcError::invalid_params(
                "Either enter a new client secret or clear it, not both",
            ));
        }
        let (before, key_path, audit, sessions) = {
            let st = self.state.read().await;
            (
                st.config.accounts.oidc.clone(),
                secret::key_path(&st.config_path),
                Arc::clone(&st.audit),
                Arc::clone(&st.sessions),
            )
        };
        let sealed = match &new_secret {
            Some(secret) => Some(secret::seal(&key_path, secret).map_err(RpcError::internal)?),
            None => None,
        };
        drop(new_secret);
        let saved = self
            .change(|accounts| {
                let current = &accounts.oidc;
                let mut next = current.with_changes(changes)?;
                match sealed {
                    _ if clear => next.client_secret = None,
                    Some(sealed) => next.client_secret = Some(sealed),
                    None if next.client_secret.is_some()
                        && current.secret_goes_elsewhere(&next) =>
                    {
                        return Err(ENTER_AGAIN.into());
                    }
                    None => {}
                }
                accounts.oidc = next;
                Ok(())
            })
            .await;
        let target = "accounts.oidc";
        if let Err(error) = saved {
            audit.record(NewEntry::new(
                caller,
                Action::OidcSettingsChanged,
                target,
                json!({"error": error.message}),
                false,
            ));
            return Err(error);
        }
        let st = self.state.read().await;
        let after = &st.config.accounts.oidc;
        let mut changed = changed_fields(&before, after);
        if before.client_secret != after.client_secret
            && !changed.iter().any(|f| f == "has_client_secret")
        {
            changed.push("client_secret".into());
            changed.sort();
        }
        // Off, or another provider: nobody stays signed in with the old one.
        if !st.config.accounts.oidc_active()
            || oidc::issuer_base(&before.issuer) != oidc::issuer_base(&after.issuer)
        {
            sessions.end_oidc_sessions();
            self.oidc_flows.cancel_all();
        }
        self.oidc_client.forget();
        tracing::info!(enabled = after.enabled, changed = ?changed, "Single sign-on settings saved");
        audit.record(NewEntry::new(
            caller,
            Action::OidcSettingsChanged,
            target,
            json!({"changed": changed, "enabled": after.enabled}),
            true,
        ));
        Ok(json!({"oidc": after.view()}))
    }

    /// `accounts.oidc.test`: read the provider's discovery document and keys
    /// with the saved settings or the ones in the request. Nothing is saved,
    /// no secret is sent and no session starts.
    pub(super) async fn oidc_test(&self, params: &Value) -> Result<Value, RpcError> {
        let empty = json!({});
        let changes = params
            .get("oidc")
            .filter(|v| !v.is_null())
            .unwrap_or(&empty);
        if !changes.is_object() {
            return Err(RpcError::invalid_params("'oidc' must be an object"));
        }
        let current = self.state.read().await.config.accounts.oidc.clone();
        let config = current
            .with_changes(changes)
            .map_err(RpcError::invalid_params)?;
        // Checked for form only: a test need not have mappings yet.
        OidcConfig {
            enabled: false,
            ..config.clone()
        }
        .validate()
        .map_err(RpcError::invalid_params)?;
        if config.issuer.trim().is_empty() {
            return Err(RpcError::invalid_params(
                "Enter the provider's issuer address",
            ));
        }
        // Nothing kept from earlier answers.
        let client = OidcClient::default();
        let failed = |error: OidcError| json!({"ok": false, "error": error.to_string(), "reason": error.reason()});
        let discovery = match client.discover(&config, true).await {
            Ok(discovery) => discovery,
            Err(error) => return Ok(failed(error)),
        };
        let keys = match client.jwks(&config, &discovery, true).await {
            Ok(keys) => keys,
            Err(error) => return Ok(failed(error)),
        };
        let mut warnings: Vec<String> = Vec::new();
        if let Some(supported) = &discovery.scopes_supported {
            let unknown: Vec<&str> = config
                .scopes
                .iter()
                .map(String::as_str)
                .filter(|s| !supported.iter().any(|x| x == s))
                .collect();
            if !unknown.is_empty() {
                warnings.push(format!(
                    "The provider does not list these scopes: {}. It may refuse the sign-in; \
                     remove them if it does.",
                    unknown.join(", ")
                ));
            }
        }
        if discovery.code_challenge_methods_supported.is_none() {
            warnings.push(
                "The provider does not say it supports PKCE; NeuroWatch always uses it (S256)."
                    .into(),
            );
        }
        if config.userinfo_groups && discovery.userinfo_endpoint.is_none() {
            warnings.push(
                "The provider has no UserInfo endpoint: groups must be in the ID token.".into(),
            );
        }
        if !config.scopes.iter().any(|s| s == "offline_access") {
            warnings.push(
                "Without the offline_access scope some providers give no refresh token, and \
                 signed-in users can then be re-checked only while their access token lasts."
                    .into(),
            );
        }
        Ok(json!({
            "ok": true,
            "issuer": discovery.issuer,
            "authorization_endpoint": discovery.authorization_endpoint,
            "token_endpoint": discovery.token_endpoint,
            "userinfo_endpoint": discovery.userinfo_endpoint,
            "jwks_uri": discovery.jwks_uri,
            "jwks_keys": keys.keys.len(),
            "signing_algs": discovery.id_token_signing_alg_values_supported,
            "code_challenge_methods": discovery.code_challenge_methods_supported,
            "redirect_uri": oidc::REDIRECT_URI_HINT,
            "warnings": warnings,
        }))
    }
}

#[cfg(test)]
#[path = "accounts_oidc_tests.rs"]
mod tests;
