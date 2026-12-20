//! Sign-ins waiting for the browser: one per `auth.oidc_begin`, until the
//! provider sends the browser back, the app cancels it, or it expires.
//!
//! Each holds its secrets: the random `state` the callback must return, the
//! `nonce` the ID token must carry, and the PKCE verifier (RFC 7636, `S256`)
//! that alone can turn the authorization code into tokens. The flow ID the
//! app polls with is another random value, never sent to the browser or the
//! provider. A finished flow's answer (a session token) is handed out once.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use crate::audit::Caller;

/// How long a sign-in may wait for the browser.
pub const FLOW_TTL: Duration = Duration::from_secs(10 * 60);
/// Sign-ins waiting at once; a new one ends the oldest beyond this.
pub const MAX_FLOWS: usize = 8;
/// A finished answer nobody polled is forgotten after this.
const KEEP_FINISHED: Duration = Duration::from_secs(2 * 60);

/// Random bytes as unpadded base64url.
pub fn random_token() -> Option<String> {
    let bytes = crate::accounts::random_bytes::<32>()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The PKCE `S256` challenge of `verifier`.
pub fn challenge_of(verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref())
}

/// Constant-time comparison (the `state`).
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (x, y)| diff | (x ^ y))
            == 0
}

/// A sign-in's secrets, given to the one callback that returns its state.
#[derive(Clone)]
pub struct Secrets {
    pub nonce: Zeroizing<String>,
    pub verifier: Zeroizing<String>,
    pub redirect_uri: String,
    pub caller: Caller,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Status {
    /// Waiting for the browser.
    Pending,
    /// The callback came; tokens are being fetched and checked.
    Exchanging,
    /// Signed in, or a two-step code is needed: the answer for the app.
    Done(Value),
    Failed(String),
    Cancelled,
    Expired,
}

struct Flow {
    status: Status,
    state: Zeroizing<String>,
    secrets: Secrets,
    expires: Instant,
    /// When it finished.
    finished: Option<Instant>,
    /// The loopback listener's task, stopped on cancel.
    task: Option<tokio::task::AbortHandle>,
}

impl Flow {
    fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn finish(&mut self, status: Status) {
        self.status = status;
        self.finished = Some(Instant::now());
        self.stop();
    }
}

/// A new sign-in's values, from [`Flows::start`].
pub struct Started {
    pub flow_id: String,
    pub state: String,
    pub nonce: String,
    pub challenge: String,
}

/// Every sign-in waiting for the browser (in memory).
#[derive(Default)]
pub struct Flows {
    flows: Mutex<HashMap<String, Flow>>,
}

fn locked(
    mutex: &Mutex<HashMap<String, Flow>>,
) -> std::sync::MutexGuard<'_, HashMap<String, Flow>> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Flows {
    fn tidy(flows: &mut HashMap<String, Flow>, now: Instant) {
        for flow in flows.values_mut() {
            if flow.status == Status::Pending && flow.expires <= now {
                flow.finish(Status::Expired);
            }
        }
        flows.retain(|_, f| {
            f.finished
                .is_none_or(|at| now.duration_since(at) < KEEP_FINISHED)
        });
    }

    /// A new sign-in for `redirect_uri`. The oldest waiting one ends when
    /// [`MAX_FLOWS`] already wait.
    pub fn start(&self, redirect_uri: String, caller: Caller) -> Option<Started> {
        let (flow_id, state, nonce) = (random_token()?, random_token()?, random_token()?);
        let verifier = Zeroizing::new(random_token()?);
        let challenge = challenge_of(&verifier);
        let now = Instant::now();
        let mut flows = locked(&self.flows);
        Self::tidy(&mut flows, now);
        let waiting = flows
            .values()
            .filter(|f| matches!(f.status, Status::Pending | Status::Exchanging))
            .count();
        if waiting >= MAX_FLOWS {
            let oldest = flows
                .iter()
                .filter(|(_, f)| f.status == Status::Pending)
                .min_by_key(|(_, f)| f.expires)
                .map(|(id, _)| id.clone());
            if let Some(flow) = oldest.and_then(|id| flows.get_mut(&id)) {
                flow.finish(Status::Cancelled);
            }
        }
        flows.insert(
            flow_id.clone(),
            Flow {
                status: Status::Pending,
                state: Zeroizing::new(state.clone()),
                secrets: Secrets {
                    nonce: Zeroizing::new(nonce.clone()),
                    verifier,
                    redirect_uri,
                    caller,
                },
                expires: now + FLOW_TTL,
                finished: None,
                task: None,
            },
        );
        Some(Started {
            flow_id,
            state,
            nonce,
            challenge,
        })
    }

    /// The listener's task of `flow_id`, stopped when it ends.
    pub fn set_task(&self, flow_id: &str, task: tokio::task::AbortHandle) {
        match locked(&self.flows).get_mut(flow_id) {
            Some(flow) if flow.status == Status::Pending => flow.task = Some(task),
            _ => task.abort(),
        }
    }

    /// Whether `flow_id` still waits for its callback.
    pub fn waiting(&self, flow_id: &str) -> bool {
        let now = Instant::now();
        locked(&self.flows)
            .get(flow_id)
            .is_some_and(|f| f.status == Status::Pending && f.expires > now)
    }

    /// The secrets of `flow_id` for the callback that returned `state`; it
    /// then stops waiting. `None`: no such waiting sign-in, or another
    /// state (the callback is refused and the sign-in goes on waiting).
    pub fn claim(&self, flow_id: &str, state: &str) -> Option<Secrets> {
        let now = Instant::now();
        let mut flows = locked(&self.flows);
        let flow = flows.get_mut(flow_id)?;
        if flow.status != Status::Pending || flow.expires <= now || !same(&flow.state, state) {
            return None;
        }
        flow.status = Status::Exchanging;
        Some(flow.secrets.clone())
    }

    /// End `flow_id` as `failed` before its callback came (the provider
    /// refused, with the right state).
    pub fn fail(&self, flow_id: &str, message: &str) {
        if let Some(flow) = locked(&self.flows).get_mut(flow_id) {
            if matches!(flow.status, Status::Pending | Status::Exchanging) {
                flow.finish(Status::Failed(message.to_owned()));
            }
        }
    }

    /// The outcome of a claimed sign-in. False when it was cancelled
    /// meanwhile: its answer is not kept (the caller ends any session it
    /// started).
    pub fn finish(&self, flow_id: &str, outcome: Result<Value, String>) -> bool {
        let mut flows = locked(&self.flows);
        match flows.get_mut(flow_id) {
            Some(flow) if flow.status == Status::Exchanging => {
                flow.finish(match outcome {
                    Ok(answer) => Status::Done(answer),
                    Err(message) => Status::Failed(message),
                });
                true
            }
            _ => false,
        }
    }

    /// Cancel `flow_id` (its listener stops at once). False if unknown.
    pub fn cancel(&self, flow_id: &str) -> bool {
        let mut flows = locked(&self.flows);
        let Some(flow) = flows.get_mut(flow_id) else {
            return false;
        };
        if matches!(flow.status, Status::Pending | Status::Exchanging) {
            flow.finish(Status::Cancelled);
        }
        true
    }

    /// What the app learns when it polls: `{status: pending}` while waiting;
    /// a finished answer once (then the flow is gone).
    pub fn poll(&self, flow_id: &str) -> Value {
        let now = Instant::now();
        let mut flows = locked(&self.flows);
        Self::tidy(&mut flows, now);
        let Some(flow) = flows.get(flow_id) else {
            return json!({"status": "expired"});
        };
        let answer = match &flow.status {
            Status::Pending => {
                let left = flow.expires.saturating_duration_since(now).as_secs();
                return json!({"status": "pending", "expires_in_secs": left});
            }
            Status::Exchanging => return json!({"status": "pending", "exchanging": true}),
            Status::Done(answer) => {
                let mut answer = answer.clone();
                if let Some(object) = answer.as_object_mut() {
                    object.insert("status".into(), json!("complete"));
                }
                answer
            }
            Status::Failed(message) => json!({"status": "failed", "error": message}),
            Status::Cancelled => json!({"status": "cancelled"}),
            Status::Expired => json!({"status": "expired"}),
        };
        flows.remove(flow_id);
        answer
    }

    /// Sign-ins waiting now (tests, status).
    pub fn waiting_count(&self) -> usize {
        locked(&self.flows)
            .values()
            .filter(|f| matches!(f.status, Status::Pending | Status::Exchanging))
            .count()
    }

    /// End every waiting sign-in (single sign-on turned off).
    pub fn cancel_all(&self) {
        for flow in locked(&self.flows).values_mut() {
            if matches!(flow.status, Status::Pending | Status::Exchanging) {
                flow.finish(Status::Cancelled);
            }
        }
    }

    /// Make every waiting sign-in out of date (tests).
    #[cfg(test)]
    pub fn expire_for_test(&self) {
        let now = Instant::now();
        for flow in locked(&self.flows).values_mut() {
            flow.expires = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_follows_rfc_7636() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let token = random_token().unwrap();
        assert_eq!(token.len(), 43, "32 random bytes");
        assert_ne!(token, random_token().unwrap());
    }

    #[test]
    fn only_the_right_state_claims_a_flow_once() {
        let flows = Flows::default();
        let started = flows
            .start("http://127.0.0.1:1/callback".into(), Caller::system())
            .unwrap();
        assert_ne!(started.flow_id, started.state);
        assert!(flows.claim(&started.flow_id, "wrong-state").is_none());
        assert!(
            flows.waiting(&started.flow_id),
            "a wrong state does not end it"
        );
        let secrets = flows.claim(&started.flow_id, &started.state).unwrap();
        assert_eq!(secrets.nonce.as_str(), started.nonce);
        assert_eq!(challenge_of(&secrets.verifier), started.challenge);
        assert!(
            flows.claim(&started.flow_id, &started.state).is_none(),
            "once"
        );
        assert_eq!(flows.poll(&started.flow_id)["status"], "pending");
        assert!(flows.finish(&started.flow_id, Ok(json!({"token": "t"}))));
        let done = flows.poll(&started.flow_id);
        assert_eq!(
            (done["status"].as_str(), done["token"].as_str()),
            (Some("complete"), Some("t"))
        );
        assert_eq!(
            flows.poll(&started.flow_id)["status"],
            "expired",
            "handed out once"
        );
    }

    #[test]
    fn cancelled_and_expired_flows_say_so_and_take_no_answer() {
        let flows = Flows::default();
        let a = flows.start("r".into(), Caller::system()).unwrap();
        assert!(flows.cancel(&a.flow_id));
        assert!(flows.claim(&a.flow_id, &a.state).is_none());
        assert_eq!(flows.poll(&a.flow_id)["status"], "cancelled");
        let b = flows.start("r".into(), Caller::system()).unwrap();
        let _ = flows.claim(&b.flow_id, &b.state).unwrap();
        assert!(flows.cancel(&b.flow_id));
        assert!(
            !flows.finish(&b.flow_id, Ok(json!({}))),
            "cancelled meanwhile"
        );
        let c = flows.start("r".into(), Caller::system()).unwrap();
        flows.expire_for_test();
        assert!(flows.claim(&c.flow_id, &c.state).is_none());
        assert_eq!(flows.poll(&c.flow_id)["status"], "expired");
        assert_eq!(flows.poll("unknown")["status"], "expired");
    }

    #[test]
    fn at_most_a_few_wait_at_once() {
        let flows = Flows::default();
        let first = flows.start("r".into(), Caller::system()).unwrap();
        for _ in 0..MAX_FLOWS {
            let _ = flows.start("r".into(), Caller::system()).unwrap();
        }
        assert_eq!(flows.waiting_count(), MAX_FLOWS);
        assert_eq!(flows.poll(&first.flow_id)["status"], "cancelled");
    }
}
