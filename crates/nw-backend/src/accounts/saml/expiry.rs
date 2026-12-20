//! SAML sessions end on time: at the IdP's `SessionNotOnOrAfter`, or after
//! the longest session the admin allows ([`super::session_end`]). A session
//! past its end is refused at its next request at once
//! ([`crate::accounts::Sessions::session`]); every [`TICK`] the ended ones
//! are removed and written to the audit log (`saml_session_ended`) with
//! their reason, whether or not a request came.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::{broadcast, RwLock};

use crate::app_state::AppState;
use crate::audit::{Action, Caller, NewEntry};

/// How often ended sessions are looked for.
pub const TICK: Duration = Duration::from_secs(30);

/// Remove ended SAML sessions and write them to the audit log; how many.
pub async fn sweep(state: &RwLock<AppState>) -> usize {
    let (sessions, audit) = {
        let st = state.read().await;
        (Arc::clone(&st.sessions), Arc::clone(&st.audit))
    };
    let ended = sessions.take_saml_ended();
    for (username, reason) in &ended {
        tracing::info!(username = %username, reason, "SAML session ended");
        audit.record(NewEntry::new(
            &Caller::system(),
            Action::SamlSessionEnded,
            username,
            json!({"method": "saml", "reason": reason}),
            true,
        ));
    }
    ended.len()
}

/// Sweep every [`TICK`] until shutdown.
pub async fn run(state: Arc<RwLock<AppState>>, mut shutdown: broadcast::Receiver<()>) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.recv() => return,
            _ = tick.tick() => {
                sweep(&state).await;
            }
        }
    }
}
