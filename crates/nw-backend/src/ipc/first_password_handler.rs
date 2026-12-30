//! IPC handler for `camera.first_password.*` ([`crate::first_password`]):
//! giving a new camera its first admin password from the Add Camera dialog.
//!
//! Methods (this recorder's own desktop only, administrators only):
//!   camera.first_password.plan   — {family, address, mac} → `Plan`; asks the
//!                                  camera, changes nothing
//!   camera.first_password.start  — {family, address, mac, password_b64,
//!                                  saved: true} → `Status`
//!   camera.first_password.status — {job_id} → `Status`
//!   camera.first_password.cancel — {job_id} → {cancelled}

use std::net::Ipv4Addr;

use base64::Engine as _;
use nw_core::ipc::RpcError;
use serde::Serialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::handler::NOT_ALLOWED;
use crate::first_password::{Family, FirstPassword, Request, LOCAL_ONLY};

#[derive(Default)]
pub struct FirstPasswordHandler {
    jobs: FirstPassword,
}

fn required<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("Missing '{key}'")))
}

fn camera(params: &Value) -> Result<(Family, Ipv4Addr, &str), RpcError> {
    let family = Family::from_id(required(params, "family")?)
        .ok_or_else(|| RpcError::invalid_params("family must be hikvision"))?;
    let address = required(params, "address")?
        .parse()
        .map_err(|_| RpcError::invalid_params("'address' is not an IPv4 address"))?;
    Ok((family, address, required(params, "mac")?))
}

fn value(result: &impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(result).map_err(|e| RpcError::internal(e.to_string()))
}

impl FirstPasswordHandler {
    #[cfg(test)]
    fn with(jobs: FirstPassword) -> Self {
        Self { jobs }
    }

    /// `local`: made on this recorder's own desktop, not by the web portal,
    /// an assistant or another computer.
    pub async fn dispatch(
        &self,
        method: &str,
        params: &Value,
        local: bool,
    ) -> Result<Value, RpcError> {
        if !local {
            return Err(RpcError {
                code: NOT_ALLOWED as i32,
                message: LOCAL_ONLY.into(),
                data: None,
            });
        }
        let expired = || RpcError::invalid_params("That job has expired. Search again.");
        match method {
            "camera.first_password.plan" => {
                let (family, address, mac) = camera(params)?;
                value(&self.jobs.plan(family, address, mac).await)
            }
            "camera.first_password.start" => {
                let (family, address, mac) = camera(params)?;
                if params.get("saved").and_then(Value::as_bool) != Some(true) {
                    return Err(RpcError::invalid_params(
                        "Save the password first: without it the camera needs a factory reset.",
                    ));
                }
                let password = base64::engine::general_purpose::STANDARD
                    .decode(required(params, "password_b64")?)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .map(Zeroizing::new)
                    .ok_or_else(|| RpcError::invalid_params("'password_b64' cannot be read"))?;
                let request = Request {
                    family,
                    address,
                    mac: mac.to_owned(),
                    password,
                };
                let status = self.jobs.start(request).map_err(RpcError::invalid_params)?;
                value(&status)
            }
            "camera.first_password.status" => {
                let status = self.jobs.status(required(params, "job_id")?);
                value(&status.ok_or_else(expired)?)
            }
            "camera.first_password.cancel" => {
                let known = self.jobs.cancel(required(params, "job_id")?);
                known
                    .then(|| json!({ "cancelled": true }))
                    .ok_or_else(expired)
            }
            _ => Err(RpcError::method_not_found()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::access::{open, required_role};

    const METHODS: [&str; 4] = [
        "camera.first_password.plan",
        "camera.first_password.start",
        "camera.first_password.status",
        "camera.first_password.cancel",
    ];

    fn request() -> Value {
        json!({"family": "hikvision", "address": "192.168.1.64", "mac": "bc:ba:c2:01:02:03",
               "password_b64": "U2VjcmV0MTIz", "saved": true, "job_id": "x"})
    }

    #[tokio::test]
    async fn only_this_recorders_desktop_may_set_a_first_password() {
        let handler = FirstPasswordHandler::default();
        for method in METHODS {
            let refused = handler.dispatch(method, &request(), false).await;
            let refused = refused.expect_err(method);
            assert_eq!(refused.code, NOT_ALLOWED as i32, "{method}");
            assert_eq!(refused.message, LOCAL_ONLY);
            // And there an administrator, when sign-in is on.
            assert_eq!(
                required_role(method),
                crate::accounts::Role::Admin,
                "{method}"
            );
            assert!(!open(method), "{method}");
        }
    }

    #[tokio::test]
    async fn a_request_must_be_complete_and_the_password_saved() {
        let handler = FirstPasswordHandler::with(FirstPassword::with(
            crate::first_password::Config::for_test(),
        ));
        for (key, bad) in [
            ("saved", json!(false)),
            ("saved", Value::Null),
            ("family", json!("axis")),
            ("family", json!("dahua")),
            ("address", json!("camera.local")),
            ("mac", json!("")),
            ("mac", json!("not a mac")),
            ("password_b64", json!("%%%")),
            ("password_b64", json!("c2hvcnQ=")),
        ] {
            let mut params = request();
            params[key] = bad.clone();
            let answer = handler.dispatch(METHODS[1], &params, true).await;
            let error = answer.expect_err(&format!("{key}={bad}"));
            assert!(!error.message.contains("Secret123"), "{}", error.message);
        }
        for method in [METHODS[2], METHODS[3], "camera.first_password.other"] {
            assert!(handler.dispatch(method, &request(), true).await.is_err());
        }
    }
}
