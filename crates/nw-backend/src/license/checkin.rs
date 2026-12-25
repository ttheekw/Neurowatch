//! The license check-in: once a day a recorder activated online asks the
//! license portal whether its license changed (an upgrade), and
//! `license.check` asks at once.
//!
//! `POST <portal>/v1/licenses/heartbeat` with the license's ids, the signed
//! license as proof, the machine ID, the install label and the version. The
//! answer carries a new license after a change. It is used only when it
//! verifies for this machine, is the same license, and allows at least as
//! much. Whatever else the portal says, and when it cannot be reached,
//! nothing changes.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::RwLock;

use super::activate::{self, ACTIVATION_TIMEOUT, DEFAULT_PORTAL_URL};
use super::{Mode, VerifiedLicense};
use crate::app_state::AppState;

/// The path of the check-in endpoint, under the portal's address.
const CHECKIN_PATH: &str = "/v1/licenses/heartbeat";

/// The request body for `license` on the machine `machine_id`.
fn body(license: &VerifiedLicense, machine_id: &str) -> Value {
    json!({
        "license_id": license.payload.license_id,
        "activation_id": license.payload.activation_id,
        "machine_id": machine_id,
        "license_token": license.token,
        "token_serial": license.payload.serial,
        "install_label": activate::this_install_label(),
        "app_version": env!("CARGO_PKG_VERSION"),
    })
}

/// Whether `new` may take the place of `current`: the same license, of the
/// same kind, allowing at least as many cameras for at least as long.
fn replaces(current: &VerifiedLicense, new: &VerifiedLicense) -> bool {
    new.token != current.token
        && new.payload.license_id == current.payload.license_id
        && new.effective_kind() == current.effective_kind()
        && new.payload.max_cameras >= current.payload.max_cameras
        && new.payload.expires_at >= current.payload.expires_at
        && !new.is_expired()
}

/// Ask the portal at `portal_url` once; whether the license changed.
pub async fn check(state: &Arc<RwLock<AppState>>, portal_url: &str) -> Result<bool, String> {
    let asked = {
        let st = state.read().await;
        let license = st
            .license
            .active()
            .ok_or("This recorder has no license to check.")?;
        let machine = st
            .license
            .machine_id()
            .ok_or("The license storage is not ready yet; try again.")?;
        body(license, &machine.display())
    };
    let answer = activate::ask(
        portal_url.to_owned(),
        CHECKIN_PATH,
        asked,
        ACTIVATION_TIMEOUT,
    )
    .await?;
    let Some(token) = answer.get("license_token").and_then(Value::as_str) else {
        return Ok(false);
    };
    let mut st = state.write().await;
    let new = st.license.verify(token)?;
    // Compared now: the license may have been changed while the portal answered.
    if !st.license.active().is_some_and(|now| replaces(now, &new)) {
        return Ok(false);
    }
    st.use_license(token)?;
    tracing::info!(
        tier = new.payload.tier,
        "The license was updated by the portal"
    );
    Ok(true)
}

/// The daily check-in: only for a license activated online and in effect (a
/// recorder activated offline is never made to contact the portal).
pub async fn daily(state: &Arc<RwLock<AppState>>) {
    let due = {
        let st = state.read().await;
        st.license
            .active()
            .is_some_and(|l| l.payload.mode == Mode::Online && !l.is_expired())
    };
    if !due {
        return;
    }
    if let Err(error) = check(state, DEFAULT_PORTAL_URL).await {
        tracing::debug!(%error, "The license check-in got no answer; nothing changes");
    }
}

#[cfg(test)]
#[path = "checkin_tests.rs"]
mod tests;
