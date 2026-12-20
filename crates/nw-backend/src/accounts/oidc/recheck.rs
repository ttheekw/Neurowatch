//! Re-checks: signed-in single sign-on users are checked with the provider
//! again, so a change there reaches sessions already open on this recorder.
//!
//! Every [`OidcConfig::recheck_interval_secs`] (default 15 minutes, from 1
//! minute to 24 hours) each single sign-on user with a live session is
//! checked with the tokens kept in memory from their sign-in:
//!
//! - **With a refresh token** (the provider issued one; most do when asked
//!   for the `offline_access` scope): the tokens are refreshed, and the new
//!   ID token (or else UserInfo) gives their groups again.
//! - **Without one:** UserInfo is asked with the access token while it is
//!   valid.
//!
//! Then:
//!
//! - **Refused** (`invalid_grant`, or UserInfo refusing a token that has not
//!   expired: the user was turned off, signed out everywhere or revoked), or
//!   **no longer in a mapped group:** their sessions end at once, and the
//!   audit log says why (`oidc_session_revoked`).
//! - **Role or cameras changed:** their record is updated; their open
//!   sessions get the new role and cameras at their next request.
//! - **The provider cannot be asked** (unreachable, TLS, a server error, a
//!   refused client secret, an ID token that fails its checks, or nothing
//!   left to check with): sessions are kept for a bounded time and tried
//!   again at the next interval. Once three intervals have passed since the
//!   provider last confirmed the user, their sessions end (fail closed), as
//!   directory sign-in does. Local accounts are never affected.
//!
//! Turning single sign-on off (or sign-in altogether), or pointing it at
//! another provider, ends every single sign-on session at once.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::{broadcast, RwLock};
use zeroize::Zeroizing;

use super::provider::OidcClient;
use super::{
    claim, groups_of, issuer_base, resolve, Check, OidcConfig, OidcError, OidcUser, Tokens,
};
use crate::accounts::directory::{Grant, UNREACHABLE_CHECKS};
use crate::app_state::AppState;
use crate::audit::{Action, Caller, NewEntry};

/// How often due re-checks are looked for.
pub const TICK: Duration = Duration::from_secs(30);

/// What a re-check decided for one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Still allowed, with the same role and cameras.
    Kept,
    /// Still allowed, with another role or other cameras.
    Updated(Grant),
    /// The provider could not be asked; sessions kept for now.
    Unreachable,
    /// Sessions ended, for this reason (an audit log code).
    Revoked(&'static str),
}

/// What the provider said about a user: their groups (none when it gave no
/// claims to read them from), and new tokens after a refresh.
#[derive(Debug)]
pub struct Answer {
    pub groups: Option<Vec<String>>,
    pub tokens: Option<Tokens>,
}

/// Whether `check` is due at `now`.
pub fn due(check: &Check, interval: Duration, now: Instant) -> bool {
    now.saturating_duration_since(check.checked) >= interval
}

/// What the provider's answer `found` means for `user`, last confirmed at
/// `check.verified`.
pub fn decide(
    found: &Result<Answer, OidcError>,
    config: &OidcConfig,
    user: &OidcUser,
    check: &Check,
    now: Instant,
) -> Outcome {
    match found {
        Ok(Answer { groups: None, .. }) => Outcome::Kept,
        Ok(Answer {
            groups: Some(groups),
            ..
        }) => match resolve(&config.mappings, groups) {
            None => Outcome::Revoked("no_mapped_group"),
            Some(grant) if grant.role == user.role && grant.cameras == user.cameras => {
                Outcome::Kept
            }
            Some(grant) => Outcome::Updated(grant),
        },
        Err(OidcError::Revoked(_)) => Outcome::Revoked("token_revoked"),
        Err(_) => {
            let unconfirmed = now.saturating_duration_since(check.verified);
            if unconfirmed >= config.recheck_interval().saturating_mul(UNREACHABLE_CHECKS) {
                Outcome::Revoked("provider_unreachable")
            } else {
                Outcome::Unreachable
            }
        }
    }
}

/// The groups in `claims`, if the groups claim is there.
fn groups_in(config: &OidcConfig, claims: &Map<String, Value>) -> Option<Vec<String>> {
    claim(claims, &config.groups_claim).map(groups_of)
}

/// UserInfo's claims for `access_token`, checked to be about `user`.
async fn userinfo_of(
    client: &OidcClient,
    config: &OidcConfig,
    discovery: &super::provider::Discovery,
    user: &OidcUser,
    access_token: &str,
) -> Result<Option<Map<String, Value>>, OidcError> {
    let Some(info) = client.userinfo(config, discovery, access_token).await? else {
        return Ok(None);
    };
    if info.get("sub").and_then(Value::as_str) != Some(user.subject.as_str()) {
        return Err(OidcError::Revoked("UserInfo is about another user".into()));
    }
    Ok(Some(info))
}

/// Ask the provider about `user` with `tokens`.
pub async fn ask(
    client: &OidcClient,
    config: &OidcConfig,
    secret: Option<&str>,
    user: &OidcUser,
    tokens: Option<&Tokens>,
    now: Instant,
) -> Result<Answer, OidcError> {
    let tokens =
        tokens.ok_or_else(|| OidcError::Settings("no tokens are kept for this sign-in".into()))?;
    let discovery = client.discover(config, false).await?;
    if let Some(refresh_token) = &tokens.refresh_token {
        let set = client
            .refresh(config, &discovery, secret, refresh_token)
            .await?;
        let fresh = set.tokens(now, Some(tokens));
        // Groups from the new ID token, or else UserInfo. A groups claim
        // missing from every answer read means no groups (providers leave
        // an empty list out); with nothing to read, the refresh alone says
        // the user is still allowed.
        let mut read = false;
        let mut groups = None;
        if let Some(id_token) = &set.id_token {
            let claims = client
                .verify_id_token(config, &discovery, id_token, None, Some(&user.subject))
                .await?;
            read = true;
            groups = groups_in(config, &claims);
        }
        if groups.is_none() && config.userinfo_groups {
            if let Some(info) =
                userinfo_of(client, config, &discovery, user, &fresh.access_token).await?
            {
                read = true;
                groups = groups_in(config, &info);
            }
        }
        return Ok(Answer {
            groups: groups.or_else(|| read.then(Vec::new)),
            tokens: Some(fresh),
        });
    }
    // No refresh token: the access token, with UserInfo, while it works.
    let expired = tokens.access_expires.is_some_and(|at| at <= now);
    if expired {
        return Err(OidcError::Settings(
            "the access token has expired and the provider gave no refresh token (ask for the \
             offline_access scope)"
                .into(),
        ));
    }
    let info = match userinfo_of(client, config, &discovery, user, &tokens.access_token).await {
        // An access token of unknown lifetime may simply have expired.
        Err(OidcError::Revoked(_)) if tokens.access_expires.is_none() => {
            return Err(OidcError::Settings(
                "the access token is no longer accepted and the provider gave no refresh token"
                    .into(),
            ))
        }
        other => other?,
    };
    let Some(info) = info else {
        return Err(OidcError::Settings(
            "the provider has no UserInfo endpoint and gave no refresh token".into(),
        ));
    };
    // Groups only when they come from UserInfo; else the answer only says
    // the user's token is still accepted.
    Ok(Answer {
        groups: config
            .userinfo_groups
            .then(|| groups_in(config, &info).unwrap_or_default()),
        tokens: None,
    })
}

/// Re-check every signed-in single sign-on user, every [`TICK`], until
/// shutdown.
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let client = OidcClient::default();
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            () = tokio::time::sleep(TICK) => {
                recheck_due(&state, &client, Instant::now()).await;
            }
        }
    }
}

/// Re-check the signed-in single sign-on users due at `now`, and act on
/// what the provider says. Returns each checked user's outcome (tests).
pub async fn recheck_due(
    state: &Arc<RwLock<AppState>>,
    client: &OidcClient,
    now: Instant,
) -> Vec<(String, Outcome)> {
    let (accounts, sessions, audit, key_path) = {
        let st = state.read().await;
        (
            st.config.accounts.clone(),
            Arc::clone(&st.sessions),
            Arc::clone(&st.audit),
            super::secret::key_path(&st.config_path),
        )
    };
    let signed_in = sessions.oidc_signed_in();
    if signed_in.is_empty() {
        return Vec::new();
    }
    let revoke = |name: &str, reason: &'static str| {
        sessions.end_user(name);
        tracing::warn!(username = %name, reason, "Single sign-on session ended");
        audit.record(NewEntry::new(
            &Caller::system(),
            Action::OidcSessionRevoked,
            name,
            json!({"method": "oidc", "reason": reason}),
            true,
        ));
    };
    if !accounts.oidc_active() {
        return signed_in
            .into_iter()
            .map(|name| {
                revoke(&name, "sso_off");
                (name, Outcome::Revoked("sso_off"))
            })
            .collect();
    }
    let config = &accounts.oidc;
    let interval = config.recheck_interval();
    let mut secret: Option<Result<Option<Zeroizing<String>>, OidcError>> = None;
    // Once the provider could not be asked, the other users due now are not
    // tried again (each try could wait for the timeout).
    let mut down: Option<OidcError> = None;
    let mut outcomes = Vec::new();
    for name in signed_in {
        let Some(user) = accounts.oidc_user(&name) else {
            revoke(&name, "user_removed");
            outcomes.push((name, Outcome::Revoked("user_removed")));
            continue;
        };
        if issuer_base(&user.issuer) != issuer_base(&config.issuer) {
            revoke(&name, "provider_changed");
            outcomes.push((name, Outcome::Revoked("provider_changed")));
            continue;
        }
        let Some(check) = sessions.oidc_check(&name) else {
            continue;
        };
        if !due(&check, interval, now) {
            continue;
        }
        let found = match &down {
            Some(error) => Err(error.clone()),
            None => {
                let opened = secret.get_or_insert_with(|| {
                    super::secret::open_stored(&key_path, config.client_secret.as_ref())
                        .map_err(OidcError::Settings)
                });
                match opened {
                    Ok(opened) => {
                        ask(
                            client,
                            config,
                            opened.as_ref().map(|s| s.as_str()),
                            user,
                            check.tokens.as_ref(),
                            now,
                        )
                        .await
                    }
                    Err(error) => Err(error.clone()),
                }
            }
        };
        if let Err(error) = &found {
            // Only failures of the provider itself stop the others' checks.
            if matches!(
                error,
                OidcError::Unreachable(_) | OidcError::Tls(_) | OidcError::Provider(_)
            ) {
                down.get_or_insert_with(|| error.clone());
            }
        }
        let outcome = decide(&found, config, user, &check, now);
        let tokens = found.ok().and_then(|answer| answer.tokens);
        match &outcome {
            Outcome::Kept => sessions.oidc_verified(&name, now, tokens),
            Outcome::Updated(grant) => match update_grant(state, &name, grant).await {
                Ok(()) => {
                    sessions.oidc_verified(&name, now, tokens);
                    tracing::info!(username = %name, role = grant.role.label(),
                        "Single sign-on user's role or cameras changed");
                    audit.record(NewEntry::new(
                        &Caller::system(),
                        Action::UserChanged,
                        name.as_str(),
                        json!({"method": "oidc", "role": grant.role, "cameras": grant.cameras}),
                        true,
                    ));
                }
                // The new role could not be kept: no session goes on with
                // the old one.
                Err(error) => {
                    tracing::warn!(username = %name, %error, "Could not store a single sign-on user's new role");
                    revoke(&name, "not_saved");
                    outcomes.push((name, Outcome::Revoked("not_saved")));
                    continue;
                }
            },
            Outcome::Unreachable => {
                sessions.oidc_unchecked(&name, now);
                tracing::warn!(username = %name, "Single sign-on user not re-checked; sessions kept for now");
            }
            Outcome::Revoked(reason) => revoke(&name, reason),
        }
        outcomes.push((name, outcome));
    }
    outcomes
}

/// Store `grant` as `name`'s role and cameras.
async fn update_grant(
    state: &Arc<RwLock<AppState>>,
    name: &str,
    grant: &Grant,
) -> Result<(), String> {
    let mut st = state.write().await;
    let mut next = st.config.accounts.clone();
    let user = next
        .oidc_users
        .iter_mut()
        .find(|u| u.username.eq_ignore_ascii_case(name))
        .ok_or("the single sign-on user was removed")?;
    user.role = grant.role;
    user.cameras.clone_from(&grant.cameras);
    next.validate()?;
    let previous = std::mem::replace(&mut st.config.accounts, next);
    if let Err(error) = st.save_config() {
        st.config.accounts = previous;
        return Err(error.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::directory::GroupMapping;
    use crate::accounts::Role;

    fn config() -> OidcConfig {
        OidcConfig {
            enabled: true,
            mappings: vec![
                GroupMapping {
                    group: "Guards".into(),
                    role: Role::Viewer,
                    cameras: vec!["cam-1".into()],
                },
                GroupMapping {
                    group: "Admins".into(),
                    role: Role::Admin,
                    cameras: Vec::new(),
                },
            ],
            ..OidcConfig::default()
        }
    }

    fn guard() -> OidcUser {
        OidcUser {
            username: "oidc:ann".into(),
            issuer: "https://idp.example.com".into(),
            subject: "sub-ann".into(),
            display_name: String::new(),
            email: String::new(),
            role: Role::Viewer,
            cameras: vec!["cam-1".into()],
            two_step: None,
        }
    }

    fn checked_at(at: Instant) -> Check {
        Check {
            checked: at,
            verified: at,
            tokens: None,
            since: at,
        }
    }

    fn groups(list: &[&str]) -> Result<Answer, OidcError> {
        Ok(Answer {
            groups: Some(list.iter().map(|g| (*g).to_owned()).collect()),
            tokens: None,
        })
    }

    #[test]
    fn the_provider_decides_who_stays_signed_in() {
        let start = Instant::now();
        let check = checked_at(start);
        let now = start + Duration::from_secs(900);
        let cfg = config();
        assert_eq!(
            decide(&groups(&["Guards"]), &cfg, &guard(), &check, now),
            Outcome::Kept
        );
        assert_eq!(
            decide(&groups(&["Guards", "admins"]), &cfg, &guard(), &check, now),
            Outcome::Updated(Grant {
                role: Role::Admin,
                cameras: vec![]
            })
        );
        assert_eq!(
            decide(&groups(&["Cleaners"]), &cfg, &guard(), &check, now),
            Outcome::Revoked("no_mapped_group")
        );
        let unknown = Ok(Answer {
            groups: None,
            tokens: None,
        });
        assert_eq!(decide(&unknown, &cfg, &guard(), &check, now), Outcome::Kept);
        assert_eq!(
            decide(
                &Err(OidcError::Revoked("invalid_grant".into())),
                &cfg,
                &guard(),
                &check,
                now
            ),
            Outcome::Revoked("token_revoked")
        );
    }

    #[test]
    fn an_unreachable_provider_keeps_sessions_for_three_intervals_only() {
        let start = Instant::now();
        let cfg = config();
        let mut check = checked_at(start);
        for error in [
            OidcError::Unreachable("timed out".into()),
            OidcError::Tls("bad certificate".into()),
            OidcError::Provider("HTTP 503".into()),
            OidcError::ClientRefused("invalid_client".into()),
            OidcError::InvalidToken("its signature is wrong".into()),
            OidcError::Settings("no refresh token".into()),
        ] {
            let found = Err(error);
            for minutes in [15, 30] {
                let now = start + Duration::from_secs(minutes * 60);
                assert_eq!(
                    decide(&found, &cfg, &guard(), &check, now),
                    Outcome::Unreachable
                );
                check.checked = now;
            }
            let now = start + Duration::from_secs(45 * 60);
            assert_eq!(
                decide(&found, &cfg, &guard(), &check, now),
                Outcome::Revoked("provider_unreachable")
            );
        }
        assert!(due(
            &check,
            Duration::from_secs(60),
            start + Duration::from_secs(46 * 60)
        ));
    }
}
