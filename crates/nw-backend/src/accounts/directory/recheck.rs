//! Re-checks: signed-in directory users are looked up again, so a change
//! in the directory reaches sessions already open on this recorder.
//!
//! Every [`DirectoryConfig::recheck_interval_secs`] (default 15 minutes,
//! from 1 minute to 24 hours) each directory user with a live session is
//! looked up with the service account:
//!
//! - **Turned off, deleted, no longer unique or no longer in a mapped
//!   group:** their sessions end at once, and the audit log says why
//!   (`directory_session_revoked`).
//! - **Role or cameras changed:** their record is updated; their open
//!   sessions get the new role and cameras at their next request.
//! - **The directory cannot be asked** (unreachable, TLS or service account
//!   failure, a garbled answer, broken settings): sessions are kept for a
//!   bounded time and the user is tried again at the next interval. Once
//!   [`UNREACHABLE_CHECKS`] intervals have passed since the directory last
//!   confirmed the user, their sessions end (fail closed): with the default
//!   15 minutes, a directory that stays unreachable ends directory sessions
//!   after at most 45 minutes plus one check (30 seconds). Local accounts
//!   are never affected.
//!
//! Turning directory sign-in off (or sign-in altogether) ends every
//! directory session at once. The 12-hour idle limit of every session
//! applies as before.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{broadcast, RwLock};

use super::{
    resolve, DirectoryAccount, DirectoryClient, DirectoryConfig, DirectoryError, DirectoryUser,
    Grant, PREFIX, UNREACHABLE_CHECKS,
};
use crate::accounts::DirectoryCheck;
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
    /// The directory could not be asked; sessions kept for now.
    Unreachable,
    /// Sessions ended, for this reason (an audit log code).
    Revoked(&'static str),
}

/// Whether `check` is due at `now`.
pub fn due(check: &DirectoryCheck, interval: Duration, now: Instant) -> bool {
    now.saturating_duration_since(check.checked) >= interval
}

/// The longest the directory may go without confirming a signed-in user.
pub fn unreachable_limit(interval: Duration) -> Duration {
    interval.saturating_mul(UNREACHABLE_CHECKS)
}

/// What the directory's answer `found` means for `user`, last confirmed at
/// `check.verified`.
pub fn decide(
    found: Result<DirectoryAccount, DirectoryError>,
    config: &DirectoryConfig,
    user: &DirectoryUser,
    check: &DirectoryCheck,
    now: Instant,
) -> Outcome {
    match found {
        Ok(account) if account.disabled => Outcome::Revoked("account_disabled"),
        Ok(account) => match resolve(&config.mappings, &account.groups) {
            None => Outcome::Revoked("no_mapped_group"),
            Some(grant) if grant.role == user.role && grant.cameras == user.cameras => {
                Outcome::Kept
            }
            Some(grant) => Outcome::Updated(grant),
        },
        Err(error) if error.is_transient() => {
            let unconfirmed = now.saturating_duration_since(check.verified);
            if unconfirmed >= unreachable_limit(config.recheck_interval()) {
                Outcome::Revoked("directory_unreachable")
            } else {
                Outcome::Unreachable
            }
        }
        Err(DirectoryError::Disabled) => Outcome::Revoked("account_disabled"),
        Err(DirectoryError::Ambiguous) => Outcome::Revoked("ambiguous_user"),
        Err(_) => Outcome::Revoked("unknown_user"),
    }
}

/// Re-check every signed-in directory user, every [`TICK`], until shutdown.
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let client = super::ldap::LdapDirectory;
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            () = tokio::time::sleep(TICK) => {
                recheck_due(&state, &client, Instant::now()).await;
            }
        }
    }
}

/// Re-check the signed-in directory users due at `now`, and act on what
/// the directory says. Returns each checked user's outcome (tests).
pub async fn recheck_due(
    state: &Arc<RwLock<AppState>>,
    client: &dyn DirectoryClient,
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
    let signed_in = sessions.directory_signed_in();
    if signed_in.is_empty() {
        return Vec::new();
    }
    let revoke = |name: &str, reason: &'static str| {
        sessions.end_user(name);
        tracing::warn!(username = %name, reason, "Directory session ended");
        audit.record(NewEntry::new(
            &Caller::system(),
            Action::DirectorySessionRevoked,
            name,
            json!({"method": "ldap", "reason": reason}),
            true,
        ));
    };
    if !accounts.directory_active() {
        return signed_in
            .into_iter()
            .map(|name| {
                revoke(&name, "directory_sign_in_off");
                (name, Outcome::Revoked("directory_sign_in_off"))
            })
            .collect();
    }
    let config = &accounts.directory;
    let interval = config.recheck_interval();
    let mut bind_password: Option<Result<zeroize::Zeroizing<String>, DirectoryError>> = None;
    // Once the directory could not be asked, the other users due now are
    // not tried again (each try could wait for the connect timeout).
    let mut down: Option<DirectoryError> = None;
    let mut outcomes = Vec::new();
    for name in signed_in {
        let Some(user) = accounts.directory_user(&name) else {
            revoke(&name, "user_removed");
            outcomes.push((name, Outcome::Revoked("user_removed")));
            continue;
        };
        let Some(check) = sessions.directory_check(&name) else {
            // Signed in before checks were kept: confirmed now.
            sessions.directory_verified(&name, now);
            continue;
        };
        if !due(&check, interval, now) {
            continue;
        }
        let found = match &down {
            Some(error) => Err(error.clone()),
            None => {
                let password = bind_password.get_or_insert_with(|| {
                    super::secret::open_stored(&key_path, config.bind_password.as_ref())
                        .map_err(DirectoryError::Settings)
                });
                match password {
                    Ok(password) => {
                        let login = name.get(PREFIX.len()..).unwrap_or_default();
                        client.lookup(config, password, login).await
                    }
                    Err(error) => Err(error.clone()),
                }
            }
        };
        if let Err(error) = &found {
            if error.is_transient() {
                down.get_or_insert_with(|| error.clone());
            }
        }
        let outcome = decide(found, config, user, &check, now);
        match &outcome {
            Outcome::Kept => sessions.directory_verified(&name, now),
            Outcome::Updated(grant) => {
                match update_grant(state, &name, grant).await {
                    Ok(()) => {
                        sessions.directory_verified(&name, now);
                        tracing::info!(username = %name, role = grant.role.label(),
                            "Directory user's role or cameras changed");
                        audit.record(NewEntry::new(
                            &Caller::system(),
                            Action::UserChanged,
                            name.as_str(),
                            json!({
                                "method": "ldap",
                                "role": grant.role,
                                "cameras": grant.cameras,
                            }),
                            true,
                        ));
                    }
                    // The new role could not be kept: no session goes on
                    // with the old one.
                    Err(error) => {
                        tracing::warn!(username = %name, %error, "Could not store a directory user's new role");
                        revoke(&name, "not_saved");
                        outcomes.push((name, Outcome::Revoked("not_saved")));
                        continue;
                    }
                }
            }
            Outcome::Unreachable => {
                sessions.directory_unchecked(&name, now);
                if let Some(error) = &down {
                    tracing::warn!(username = %name, %error,
                        "Directory user not re-checked; sessions kept for now");
                }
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
        .directory_users
        .iter_mut()
        .find(|u| u.username.eq_ignore_ascii_case(name))
        .ok_or("the directory user was removed")?;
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

    fn config(interval_secs: u64) -> DirectoryConfig {
        DirectoryConfig {
            enabled: true,
            recheck_interval_secs: interval_secs,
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
            ..Default::default()
        }
    }

    fn guard() -> DirectoryUser {
        DirectoryUser {
            username: "directory:ann".into(),
            dn: "CN=Ann,DC=example,DC=com".into(),
            role: Role::Viewer,
            cameras: vec!["cam-1".into()],
            two_step: None,
        }
    }

    fn account(groups: &[&str], disabled: bool) -> DirectoryAccount {
        DirectoryAccount {
            dn: "CN=Ann,DC=example,DC=com".into(),
            login: "ann".into(),
            groups: groups
                .iter()
                .map(|g| format!("CN={g},DC=example,DC=com"))
                .collect(),
            disabled,
        }
    }

    fn checked_at(at: Instant) -> DirectoryCheck {
        DirectoryCheck {
            checked: at,
            verified: at,
        }
    }

    #[test]
    fn a_check_is_due_once_the_interval_has_passed() {
        let start = Instant::now();
        let check = checked_at(start);
        let interval = Duration::from_secs(900);
        assert!(!due(&check, interval, start + Duration::from_secs(899)));
        assert!(due(&check, interval, start + interval));
    }

    #[test]
    fn the_directory_decides_who_stays_signed_in() {
        let start = Instant::now();
        let check = checked_at(start);
        let cfg = config(900);
        let now = start + Duration::from_secs(900);
        assert_eq!(
            decide(Ok(account(&["Guards"], false)), &cfg, &guard(), &check, now),
            Outcome::Kept
        );
        assert_eq!(
            decide(
                Ok(account(&["Guards", "Admins"], false)),
                &cfg,
                &guard(),
                &check,
                now
            ),
            Outcome::Updated(Grant {
                role: Role::Admin,
                cameras: Vec::new()
            })
        );
        assert_eq!(
            decide(Ok(account(&["Guards"], true)), &cfg, &guard(), &check, now),
            Outcome::Revoked("account_disabled")
        );
        assert_eq!(
            decide(
                Ok(account(&["Cleaners"], false)),
                &cfg,
                &guard(),
                &check,
                now
            ),
            Outcome::Revoked("no_mapped_group")
        );
        assert_eq!(
            decide(Err(DirectoryError::NotFound), &cfg, &guard(), &check, now),
            Outcome::Revoked("unknown_user")
        );
        assert_eq!(
            decide(Err(DirectoryError::Ambiguous), &cfg, &guard(), &check, now),
            Outcome::Revoked("ambiguous_user")
        );
        assert_eq!(
            decide(Err(DirectoryError::Disabled), &cfg, &guard(), &check, now),
            Outcome::Revoked("account_disabled")
        );
    }

    #[test]
    fn an_unreachable_directory_keeps_sessions_for_three_intervals_only() {
        let start = Instant::now();
        let cfg = config(900);
        let down = || Err(DirectoryError::Unreachable("timed out".into()));
        let mut check = checked_at(start);
        // Missed checks at 15 and 30 minutes: kept.
        for minutes in [15, 30] {
            let now = start + Duration::from_secs(minutes * 60);
            assert_eq!(
                decide(down(), &cfg, &guard(), &check, now),
                Outcome::Unreachable
            );
            check.checked = now;
        }
        // 45 minutes without the directory confirming the user: ended.
        let now = start + Duration::from_secs(45 * 60);
        assert_eq!(
            decide(down(), &cfg, &guard(), &check, now),
            Outcome::Revoked("directory_unreachable")
        );
        // Every failure that says nothing about the user counts the same.
        for error in [
            DirectoryError::Tls("bad certificate".into()),
            DirectoryError::ServiceBind("wrong bind DN or password".into()),
            DirectoryError::Settings("enter it again".into()),
            DirectoryError::Protocol("garbled".into()),
        ] {
            assert_eq!(
                decide(
                    Err(error.clone()),
                    &cfg,
                    &guard(),
                    &check,
                    start + Duration::from_secs(60)
                ),
                Outcome::Unreachable
            );
            assert_eq!(
                decide(Err(error), &cfg, &guard(), &check, now),
                Outcome::Revoked("directory_unreachable")
            );
        }
        // The limit follows the interval.
        assert_eq!(
            unreachable_limit(Duration::from_secs(60)),
            Duration::from_secs(180)
        );
    }
}
