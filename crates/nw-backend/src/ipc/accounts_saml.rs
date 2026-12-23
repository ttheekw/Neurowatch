//! SAML 2.0 methods of the accounts handler: signing in through the system
//! browser, and the admin's SAML settings ([`crate::accounts::saml`]).
//!
//! A sign-in runs as OpenID Connect's does: `auth.saml_begin` starts the
//! loopback ACS listener and gives the app the IdP address to open (with the
//! `AuthnRequest`) and a flow ID; the app polls `auth.saml_poll` until the
//! IdP's answer came (or `auth.saml_cancel`s it). The answer is checked when
//! it is posted, and the browser is told how it went. Every outcome is in
//! the audit log with its reason; the assertion never is.

use std::sync::Arc;

use base64::Engine as _;
use nw_core::ipc::RpcError;
use serde_json::{json, Map, Value};
use time::OffsetDateTime;
use tokio::sync::RwLock;

use super::oidc_methods::change_accounts;
use super::{text, user_json, AccountsHandler};
use crate::accounts::directory::Grant;
use crate::accounts::oidc::flow::{Flows, Secrets, FLOW_TTL};
use crate::accounts::oidc::loopback::page;
use crate::accounts::saml::replay::ReplayCache;
use crate::accounts::saml::response::{self, Expect};
use crate::accounts::saml::{
    self, acs, metadata, request, Identity, SamlConfig, SamlError, SamlUser,
};
use crate::accounts::{self, AccountsConfig};
use crate::app_state::AppState;
use crate::audit::{Action, AuditLog, Caller, NewEntry};

pub(super) const CHANGE_WITH_IDP: &str =
    "SAML single sign-on accounts change their password with their identity provider, not here.";
/// The audit log's target when the user is not known yet.
const UNKNOWN: &str = "[unknown]";
const NOT_RECOGNISED: &str = "This sign-in page is out of date or was already used. Go back to \
     NeuroWatch and start the sign-in again.";
/// The longest `SAMLResponse` taken, base64.
const MAX_RESPONSE_B64: usize = acs::MAX_BODY;
/// A certificate this close to its end is warned about.
const EXPIRY_WARNING: time::Duration = time::Duration::days(30);

/// What `auth.status` says about SAML to anyone: whether it is on and the
/// IdP's name, never an address or certificate.
pub(super) fn status(accounts: &AccountsConfig) -> Value {
    if accounts.saml_active() {
        json!({"enabled": true, "label": accounts.saml.display_label()})
    } else {
        json!({"enabled": false})
    }
}

fn name_taken(name: &str) -> String {
    format!(
        "Another SAML account already has the name '{name}' on this recorder. Ask an admin to \
         remove the old one under Users & Permissions."
    )
}

/// Keep `identity` (of the IdP `idp`) with `grant`: as OpenID Connect does,
/// keyed by the IdP's entity ID and the user's `NameID`. Returns the name.
fn remember(
    accounts: &mut AccountsConfig,
    idp: &str,
    identity: &Identity,
    grant: &Grant,
    signed_in: &[String],
) -> Result<String, String> {
    if let Some(user) = accounts
        .saml_users
        .iter_mut()
        .find(|u| u.idp_entity_id == idp && u.name_id == identity.name_id)
    {
        user.role = grant.role;
        user.cameras.clone_from(&grant.cameras);
        user.display_name.clone_from(&identity.display_name);
        user.email.clone_from(&identity.email);
        return Ok(user.username.clone());
    }
    if let Some(index) = accounts
        .saml_users
        .iter()
        .position(|u| u.username.eq_ignore_ascii_case(&identity.username))
    {
        if accounts
            .saml_users
            .get(index)
            .is_some_and(|u| u.idp_entity_id == idp)
        {
            return Err(name_taken(&identity.username));
        }
        // A record from an IdP no longer used makes way.
        accounts.saml_users.remove(index);
    }
    if accounts.saml_users.len() >= saml::MAX_SAML_USERS {
        let idle = accounts
            .saml_users
            .iter()
            .position(|u| u.two_step.is_none() && !signed_in.contains(&u.username.to_lowercase()))
            .ok_or("This recorder keeps too many SAML users; remove some under Users")?;
        accounts.saml_users.remove(idle);
    }
    accounts.saml_users.push(SamlUser {
        username: identity.username.to_lowercase(),
        idp_entity_id: idp.to_owned(),
        name_id: identity.name_id.clone(),
        display_name: identity.display_name.clone(),
        email: identity.email.clone(),
        role: grant.role,
        cameras: grant.cameras.clone(),
        two_step: None,
    });
    Ok(identity.username.to_lowercase())
}

/// Whether `accounts` already keeps `identity` of `idp` with `grant`.
fn unchanged(accounts: &AccountsConfig, idp: &str, identity: &Identity, grant: &Grant) -> bool {
    accounts.saml_users.iter().any(|u| {
        u.idp_entity_id == idp
            && u.name_id == identity.name_id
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

fn audit_failed(audit: &AuditLog, caller: &Caller, target: &str, reason: &str, detail: &str) {
    let who = Caller {
        actor: "unknown".into(),
        source: caller.source.clone(),
        label: None,
    };
    let details = if detail.is_empty() {
        json!({"method": "saml", "reason": reason})
    } else {
        json!({"method": "saml", "reason": reason, "detail": response::clean(detail, 300)})
    };
    audit.record(NewEntry::new(
        &who,
        Action::SignInFailed,
        target,
        details,
        false,
    ));
}

/// What the user is told when the IdP's answer was refused, by kind.
fn failure_message(error: &SamlError, label: &str) -> String {
    match error {
        SamlError::Status { code, detail, .. } => {
            let cancelled =
                detail.as_deref() == Some("AuthnFailed") || detail.as_deref() == Some("NoPassive");
            if cancelled {
                format!("The sign-in was cancelled or refused at {label}.")
            } else {
                format!("{label} could not sign you in ({code}).")
            }
        }
        SamlError::Time(_) => "The sign-in could not be verified: the times in the IdP's \
             answer do not hold. Check this computer's clock and try again."
            .into(),
        SamlError::Replayed => "This sign-in answer was already used. Start the sign-in \
             again."
            .into(),
        SamlError::Settings(_) => "SAML single sign-on is not set up completely. Sign in with \
             a local account and check the SAML settings."
            .into(),
        _ => "The sign-in could not be verified. Try again; if it keeps failing, ask an admin \
             to check the SAML settings."
            .into(),
    }
}

/// What a sign-in needs after `auth.saml_begin` answered: shared with the
/// ACS listener's task.
#[derive(Clone)]
pub(super) struct SamlSso {
    pub state: Arc<RwLock<AppState>>,
    pub flows: Arc<Flows>,
    pub replay: Arc<ReplayCache>,
}

impl SamlSso {
    /// Answer the IdP's post for `flow_id`.
    async fn acs(&self, flow_id: &str, pairs: Vec<(String, String)>) -> (u16, String) {
        let get = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let refused = |message: &str| (400, page("Sign-in not completed", message, false));
        let Some(relay_state) = get("RelayState") else {
            return refused(NOT_RECOGNISED);
        };
        // Only the post with this sign-in's RelayState goes on; others leave
        // it waiting.
        let Some(secrets) = self.flows.claim(flow_id, relay_state) else {
            return refused(NOT_RECOGNISED);
        };
        let (label, audit) = {
            let st = self.state.read().await;
            (
                st.config.accounts.saml.display_label().to_owned(),
                Arc::clone(&st.audit),
            )
        };
        let Some(encoded) =
            get("SAMLResponse").filter(|r| !r.is_empty() && r.len() <= MAX_RESPONSE_B64)
        else {
            audit_failed(
                &audit,
                &secrets.caller,
                UNKNOWN,
                "invalid_response",
                "no SAMLResponse",
            );
            let message = format!("{label} sent the browser back without a sign-in.");
            self.flows.finish(flow_id, Err(message.clone()));
            return refused(&message);
        };
        let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(compact.as_bytes())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        let Some(xml) = decoded else {
            audit_failed(
                &audit,
                &secrets.caller,
                UNKNOWN,
                "invalid_response",
                "not base64 XML",
            );
            let message = format!("{label} sent an answer that cannot be read.");
            self.flows.finish(flow_id, Err(message.clone()));
            return refused(&message);
        };
        match self.sign_in(&secrets, &xml).await {
            Ok(answer) => {
                if !self.flows.finish(flow_id, Ok(answer.clone())) {
                    // Cancelled in the app meanwhile: no session goes on.
                    if let Some(token) = answer.get("token").and_then(Value::as_str) {
                        Arc::clone(&self.state.read().await.sessions).logout(token);
                    }
                    return (
                        200,
                        page(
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
                (200, page("Signed in to NeuroWatch", text, true))
            }
            Err(message) => {
                self.flows.finish(flow_id, Err(message.clone()));
                (200, page("Sign-in failed", &message, false))
            }
        }
    }

    /// Check the IdP's response and turn it into a session (or a two-step
    /// challenge). `Err`: what the user is told.
    async fn sign_in(&self, secrets: &Secrets, xml: &str) -> Result<Value, String> {
        let (accounts, sessions, audit) = {
            let st = self.state.read().await;
            (
                st.config.accounts.clone(),
                Arc::clone(&st.sessions),
                Arc::clone(&st.audit),
            )
        };
        let caller = &secrets.caller;
        if !accounts.saml_active() {
            audit_failed(&audit, caller, UNKNOWN, "sso_off", "");
            return Err(
                "SAML single sign-on was turned off on this recorder. Sign in with a local \
                 account."
                    .into(),
            );
        }
        let config = &accounts.saml;
        let label = config.display_label().to_owned();
        let failed = |target: &str, error: &SamlError| {
            tracing::warn!(%error, reason = error.reason(), "SAML sign-in refused");
            audit_failed(&audit, caller, target, error.reason(), &error.to_string());
            failure_message(error, &label)
        };
        let keys: Vec<saml::x509::PublicKey> = match config.certificates() {
            Ok(certificates) => certificates.into_iter().map(|c| c.key).collect(),
            Err(error) => return Err(failed(UNKNOWN, &SamlError::Settings(error))),
        };
        let now = OffsetDateTime::now_utc();
        let request_id = format!("_{}", secrets.nonce.as_str());
        let expect = Expect {
            idp_entity_id: config.idp_entity_id.trim(),
            sp_entity_id: config.sp_entity(),
            acs_url: &secrets.redirect_uri,
            request_id: &request_id,
            now,
        };
        // Checking signatures is CPU work: off the async workers.
        let checked = {
            let xml = xml.to_owned();
            let expect_owned = (
                expect.idp_entity_id.to_owned(),
                expect.sp_entity_id.to_owned(),
                expect.acs_url.to_owned(),
                request_id.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let (idp, sp, acs, id) = &expect_owned;
                response::validate(
                    &xml,
                    &keys,
                    &Expect {
                        idp_entity_id: idp,
                        sp_entity_id: sp,
                        acs_url: acs,
                        request_id: id,
                        now,
                    },
                )
            })
            .await
            .map_err(|_| "Could not check the sign-in".to_owned())?
        };
        let assertion = checked.map_err(|e| failed(UNKNOWN, &e))?;
        let identity = saml::identity_of(config, &assertion);
        if !self
            .replay
            .use_once(&assertion.id, assertion.valid_until, now)
        {
            return Err(failed(&identity.username, &SamlError::Replayed));
        }
        let Some(grant) = crate::accounts::oidc::resolve(&config.mappings, &identity.groups) else {
            tracing::warn!(username = %identity.username, "SAML sign-in refused: no mapped group");
            audit_failed(&audit, caller, &identity.username, "no_mapped_group", "");
            return Err(format!(
                "Your {label} account is not allowed to use this recorder. Ask an admin to give \
                 one of your groups a role here."
            ));
        };
        let idp = config.idp_entity_id.trim().to_owned();
        let mut name = identity.username.clone();
        if !unchanged(&accounts, &idp, &identity, &grant) {
            let signed_in = sessions.saml_signed_in();
            let mut kept = None;
            let saved = change_accounts(&self.state, |accounts| {
                kept = Some(remember(accounts, &idp, &identity, &grant, &signed_in)?);
                Ok(())
            })
            .await;
            if let Err(error) = saved {
                tracing::warn!(username = %identity.username, error = %error.message, "SAML user not stored");
                let reason = if error.message.contains("already has the name") {
                    "name_taken"
                } else {
                    "not_saved"
                };
                audit_failed(&audit, caller, &identity.username, reason, "");
                return Err(error.message);
            }
            name = kept.unwrap_or(name);
        } else if let Some(user) = accounts
            .saml_users
            .iter()
            .find(|u| u.idp_entity_id == idp && u.name_id == identity.name_id)
        {
            name.clone_from(&user.username);
        }
        let (lasts, end_reason) = saml::session_end(config, &assertion, now);
        sessions.saml_signed_in_until(&name, lasts, end_reason);
        let st = self.state.read().await;
        let user = st
            .config
            .accounts
            .saml_user(&name)
            .ok_or_else(|| "Could not start the sign-in".to_owned())?;
        let trusted = st.config.accounts.saml.trust_provider_mfa && identity.mfa;
        let details = |second_step: bool| {
            json!({
                "method": "saml",
                "provider_mfa": identity.mfa,
                "second_step": second_step,
                "authn_context": assertion.authn_context,
                "session_ends_in_secs": lasts.as_secs(),
            })
        };
        // NeuroWatch's own second step, unless the IdP's is trusted and the
        // assertion shows one. Not signed in yet, so no entry:
        // `auth.login_code` records the outcome, with these details.
        if user.two_step.is_some() && !trusted {
            let challenge = st
                .sessions
                .start_saml_challenge(user, details(true))
                .ok_or_else(|| "Could not start the sign-in".to_owned())?;
            tracing::info!(username = %name, "SAML sign-in passed; waiting for the two-step code");
            return Ok(json!({"two_step": {
                "challenge": challenge,
                "expires_in": accounts::CHALLENGE_TTL.as_secs(),
            }}));
        }
        let (token, session) = st.sessions.start_saml_session(user)?;
        audit_ok(&audit, caller, &name, details(false));
        Ok(json!({"token": token, "user": user_json(&st.config.accounts, &session)}))
    }
}

/// The audit diff of two settings: each changed field, before and after.
fn diff(before: &SamlConfig, after: &SamlConfig) -> (Vec<String>, Map<String, Value>) {
    let (before, after) = (before.audit_view(), after.audit_view());
    let mut changed = Vec::new();
    let mut diff = Map::new();
    if let Some(fields) = after.as_object() {
        for (key, value) in fields {
            let old = before.get(key.as_str()).cloned().unwrap_or(Value::Null);
            if old != *value {
                changed.push(key.clone());
                diff.insert(key.clone(), json!({"before": old, "after": value}));
            }
        }
    }
    changed.sort();
    (changed, diff)
}

fn changes_of(params: &Value) -> Result<Value, RpcError> {
    match params.get("saml") {
        None | Some(Value::Null) => Ok(json!({})),
        Some(value) if value.is_object() => Ok(value.clone()),
        Some(_) => Err(RpcError::invalid_params("'saml' must be an object")),
    }
}

impl AccountsHandler {
    pub(super) fn saml_sso(&self) -> SamlSso {
        SamlSso {
            state: Arc::clone(&self.state),
            flows: Arc::clone(&self.saml_flows),
            replay: Arc::clone(&self.saml_replay),
        }
    }

    /// `auth.saml_begin`: start a sign-in in the browser.
    pub(super) async fn saml_begin(&self, caller: &Caller) -> Result<Value, RpcError> {
        let accounts = self.state.read().await.config.accounts.clone();
        if !accounts.enabled {
            return Err(RpcError::invalid_params("Sign-in is not turned on"));
        }
        if !accounts.saml.enabled {
            return Err(RpcError::invalid_params(
                "SAML single sign-on is not turned on; use a local account",
            ));
        }
        let config = &accounts.saml;
        if config.acs_port != 0 {
            // One listener on a fixed port: an earlier sign-in gives way.
            self.saml_flows.cancel_all();
        }
        let (listener, acs_url) = acs::bind(config.acs_port).await.map_err(|error| {
            tracing::error!(%error, port = config.acs_port, "Could not open the SAML sign-in's loopback address");
            if error.kind() == std::io::ErrorKind::AddrInUse {
                RpcError::invalid_params(format!(
                    "Port {} on this computer is used by another program, so the sign-in \
                     cannot receive the IdP's answer. Ask an admin to choose another ACS port.",
                    config.acs_port
                ))
            } else {
                RpcError::internal("Could not start the sign-in")
            }
        })?;
        let started = self
            .saml_flows
            .start(acs_url.clone(), caller.clone())
            .ok_or_else(|| RpcError::internal("Could not start the sign-in"))?;
        let request_id = format!("_{}", started.nonce);
        let authn = request::AuthnRequest {
            id: &request_id,
            sp_entity_id: config.sp_entity(),
            acs_url: &acs_url,
            sso_url: config.sso_url.trim(),
            name_id_format: &config.name_id_format,
            issued: OffsetDateTime::now_utc(),
        };
        let authorize_url = authn.redirect_url(&started.state).map_err(|error| {
            self.saml_flows.cancel(&started.flow_id);
            tracing::warn!(%error, "SAML sign-in cannot start");
            RpcError::invalid_params(
                "SAML single sign-on is not set up completely. Sign in with a local account.",
            )
        })?;
        let sso = self.saml_sso();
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
                acs::serve(listener, deadline, waiting, move |pairs| {
                    let sso = sso.clone();
                    let id = id.clone();
                    async move { sso.acs(&id, pairs).await }
                })
                .await;
            }
        });
        self.saml_flows.set_task(&flow_id, task.abort_handle());
        tracing::info!("SAML sign-in started; waiting for the browser");
        Ok(json!({
            "flow_id": flow_id,
            "authorize_url": authorize_url,
            "expires_in_secs": FLOW_TTL.as_secs(),
            "label": config.display_label(),
        }))
    }

    /// `auth.saml_poll`: how a sign-in is going.
    pub(super) fn saml_poll(&self, params: &Value) -> Result<Value, RpcError> {
        let flow_id = text(params, "flow_id")?;
        Ok(self.saml_flows.poll(flow_id))
    }

    /// `auth.saml_cancel`: stop a sign-in and its listener.
    pub(super) fn saml_cancel(&self, params: &Value) -> Result<Value, RpcError> {
        let flow_id = text(params, "flow_id")?;
        let cancelled = self.saml_flows.cancel(flow_id);
        if cancelled {
            tracing::info!("SAML sign-in cancelled in the app");
        }
        Ok(json!({"cancelled": cancelled}))
    }

    /// `accounts.saml.get`: the settings.
    pub(super) async fn saml_get(&self) -> Value {
        let st = self.state.read().await;
        json!({"saml": st.config.accounts.saml.view()})
    }

    /// `accounts.saml.set`: save SAML settings. Turning SAML off, or another
    /// IdP, signs every SAML user out.
    pub(super) async fn saml_set(
        &self,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        let changes = params
            .get("saml")
            .filter(|v| v.is_object())
            .ok_or_else(|| RpcError::invalid_params("Missing 'saml'"))?;
        let (before, audit, sessions) = {
            let st = self.state.read().await;
            (
                st.config.accounts.saml.clone(),
                Arc::clone(&st.audit),
                Arc::clone(&st.sessions),
            )
        };
        let saved = self
            .change(|accounts| {
                accounts.saml = accounts.saml.with_changes(changes)?;
                Ok(())
            })
            .await;
        let target = "accounts.saml";
        if let Err(error) = saved {
            audit.record(NewEntry::new(
                caller,
                Action::SamlSettingsChanged,
                target,
                json!({"error": error.message}),
                false,
            ));
            return Err(error);
        }
        let st = self.state.read().await;
        let after = &st.config.accounts.saml;
        let (changed, diff) = diff(&before, after);
        if !st.config.accounts.saml_active()
            || before.idp_entity_id.trim() != after.idp_entity_id.trim()
        {
            self.saml_flows.cancel_all();
            for name in sessions.end_saml_sessions() {
                audit.record(NewEntry::new(
                    &Caller::system(),
                    Action::SamlSessionEnded,
                    &name,
                    json!({"method": "saml", "reason": "settings_changed"}),
                    true,
                ));
            }
        }
        tracing::info!(enabled = after.enabled, changed = ?changed, "SAML settings saved");
        audit.record(NewEntry::new(
            caller,
            Action::SamlSettingsChanged,
            target,
            json!({"changed": changed, "diff": diff, "enabled": after.enabled}),
            true,
        ));
        Ok(json!({"saml": after.view()}))
    }

    /// `accounts.saml.test`: check the saved settings or the ones in the
    /// request: their form, what sign-in needs, the certificates' dates,
    /// the ACS port, and the metadata address if there is one. Nothing is
    /// saved and nobody signs in.
    pub(super) async fn saml_test(&self, params: &Value) -> Result<Value, RpcError> {
        let changes = changes_of(params)?;
        let current = self.state.read().await.config.accounts.saml.clone();
        let config = current
            .with_changes(&changes)
            .map_err(RpcError::invalid_params)?;
        SamlConfig {
            enabled: false,
            ..config.clone()
        }
        .validate()
        .map_err(RpcError::invalid_params)?;
        let now = OffsetDateTime::now_utc();
        let mut errors: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        if config.idp_entity_id.trim().is_empty() {
            errors.push("Enter the IdP entity ID (or import the IdP's metadata).".into());
        }
        if config.sso_url.trim().is_empty() {
            errors.push("Enter the IdP sign-in address.".into());
        }
        if config.mappings.is_empty() {
            errors.push("Map at least one IdP group to a role.".into());
        }
        let certificates = config.certificates().unwrap_or_default();
        if certificates.is_empty() {
            errors.push("Add the IdP's signing certificate.".into());
        }
        let format = &time::format_description::well_known::Rfc3339;
        for certificate in &certificates {
            let name = if certificate.subject.is_empty() {
                certificate.fingerprint()
            } else {
                certificate.subject.clone()
            };
            let end = certificate.not_after.format(format).unwrap_or_default();
            if certificate.not_after <= now {
                warnings.push(format!(
                    "The certificate '{name}' expired on {end}; ask the IdP's admin whether it \
                     still signs with it."
                ));
            } else if certificate.not_after <= now + EXPIRY_WARNING {
                warnings.push(format!(
                    "The certificate '{name}' expires on {end}; add the IdP's next certificate \
                     before then."
                ));
            }
            if certificate.not_before > now {
                warnings.push(format!(
                    "The certificate '{name}' is not valid yet (check this computer's clock)."
                ));
            }
        }
        if config.acs_port == 0 {
            warnings.push(format!(
                "No fixed ACS port: many IdPs need the exact ACS address registered. Set a \
                 fixed port (for example {}) and register its ACS address.",
                saml::SUGGESTED_ACS_PORT
            ));
        } else if self.saml_flows.waiting_count() == 0 {
            match tokio::net::TcpListener::bind(("127.0.0.1", config.acs_port)).await {
                Ok(listener) => drop(listener),
                Err(_) => warnings.push(format!(
                    "Port {} on this computer is used by another program now; sign-in would \
                     fail. Choose another ACS port.",
                    config.acs_port
                )),
            }
        }
        let mut metadata_report = Value::Null;
        if !config.metadata_url.trim().is_empty() {
            metadata_report = match metadata::fetch(
                &config.metadata_url,
                &config.ca_file,
                &config.fingerprint,
            )
            .await
            .and_then(|text| metadata::parse(&text).map_err(SamlError::Metadata))
            {
                Ok(found) => {
                    let entity_matches = found.entity_id == config.idp_entity_id.trim();
                    let sso_matches =
                        found.sso_url.is_empty() || found.sso_url == config.sso_url.trim();
                    let unknown: Vec<String> = found
                        .certificates
                        .iter()
                        .filter(|c| !certificates.iter().any(|k| k.der == c.der))
                        .map(|c| c.fingerprint())
                        .collect();
                    if !entity_matches {
                        warnings.push(format!(
                            "The metadata names the IdP '{}', not the entity ID entered.",
                            response::clean(&found.entity_id, 200)
                        ));
                    }
                    if !sso_matches {
                        warnings.push(
                            "The metadata's sign-in address differs from the one entered.".into(),
                        );
                    }
                    if !unknown.is_empty() {
                        warnings.push(format!(
                            "The metadata has signing certificates not entered here ({}): the \
                             IdP may be rotating its certificate. Import the metadata again.",
                            unknown.join(", ")
                        ));
                    }
                    warnings.extend(found.warnings.iter().cloned());
                    json!({
                        "reachable": true,
                        "entity_id": found.entity_id,
                        "entity_id_matches": entity_matches,
                        "sso_url_matches": sso_matches,
                        "certificates_match": unknown.is_empty(),
                    })
                }
                Err(error) => {
                    errors.push(error.to_string());
                    json!({"reachable": false, "error": error.to_string(), "reason": error.reason()})
                }
            };
        }
        let summaries: Vec<Value> = certificates.iter().map(|c| c.summary(now)).collect();
        Ok(json!({
            "ok": errors.is_empty(),
            "error": errors.first(),
            "errors": errors,
            "warnings": warnings,
            "certificates": summaries,
            "metadata": metadata_report,
            "sp_entity_id": config.sp_entity(),
            "acs_url": config.acs_url_hint(),
        }))
    }

    /// `accounts.saml.import_metadata`: read IdP metadata, pasted (`xml`) or
    /// from an `https://` address (`url`, with `ca_file` or `fingerprint`, by
    /// default the saved ones). Nothing is saved.
    pub(super) async fn saml_import_metadata(&self, params: &Value) -> Result<Value, RpcError> {
        let field = |key: &str| -> Result<Option<String>, RpcError> {
            match params.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(RpcError::invalid_params(format!("'{key}' must be text"))),
            }
        };
        let saved = self.state.read().await.config.accounts.saml.clone();
        let text = match (field("xml")?, field("url")?) {
            (Some(xml), None) => xml,
            (None, Some(url)) => {
                let ca_file = field("ca_file")?.unwrap_or_else(|| saved.ca_file.clone());
                let fingerprint =
                    field("fingerprint")?.unwrap_or_else(|| saved.fingerprint.clone());
                crate::accounts::directory::tls::check_trust_of(&ca_file, &fingerprint)
                    .map_err(RpcError::invalid_params)?;
                match metadata::fetch(&url, &ca_file, &fingerprint).await {
                    Ok(text) => text,
                    Err(error) => {
                        return Ok(
                            json!({"ok": false, "error": error.to_string(), "reason": error.reason()}),
                        )
                    }
                }
            }
            (Some(_), Some(_)) => {
                return Err(RpcError::invalid_params(
                    "Paste the metadata or give its address, not both",
                ))
            }
            (None, None) => {
                return Err(RpcError::invalid_params(
                    "Paste the IdP's metadata, or give its https:// address",
                ))
            }
        };
        match metadata::parse(&text) {
            Ok(found) => {
                let now = OffsetDateTime::now_utc();
                tracing::info!(entity_id = %found.entity_id, certificates = found.certificates.len(), "IdP metadata read");
                Ok(json!({
                    "ok": true,
                    "entity_id": found.entity_id,
                    "sso_url": found.sso_url,
                    "idp_certificates": found.certificates.iter().map(saml::x509::Certificate::pem).collect::<Vec<_>>(),
                    "certificates": found.certificates.iter().map(|c| c.summary(now)).collect::<Vec<_>>(),
                    "warnings": found.warnings,
                }))
            }
            Err(error) => {
                let error = SamlError::Metadata(error);
                Ok(json!({"ok": false, "error": error.to_string(), "reason": error.reason()}))
            }
        }
    }

    /// `accounts.saml.sp_metadata`: this recorder's SP metadata for the IdP's
    /// admin, with the saved settings or the ones in the request.
    pub(super) async fn saml_sp_metadata(&self, params: &Value) -> Result<Value, RpcError> {
        let changes = changes_of(params)?;
        let current = self.state.read().await.config.accounts.saml.clone();
        let config = current
            .with_changes(&changes)
            .map_err(RpcError::invalid_params)?;
        let acs_url = config.acs_url_hint();
        Ok(json!({
            "xml": request::sp_metadata(config.sp_entity(), &acs_url, &config.name_id_format),
            "sp_entity_id": config.sp_entity(),
            "acs_url": acs_url,
        }))
    }
}

#[cfg(test)]
#[path = "accounts_saml_tests.rs"]
mod tests;
