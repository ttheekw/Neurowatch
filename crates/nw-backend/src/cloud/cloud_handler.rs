//! Local JSON-RPC facade for the optional cloud node link.

use nw_core::json::ValueExt;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::cloud::link::device_trust::{DeviceKind, DeviceRole};
use crate::cloud::link::key_handover::{self, KeyHandover};
use crate::cloud::link::{CloudError, CloudNode, EnrollmentInput};
use crate::cloud::media_publish::PublisherSupervisor;

/// `cloud.begin` params: the portal's single enrollment code and a node name.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BeginRequest {
    enrollment_code: String,
    display_label: String,
}

/// The request shape used before enrollment codes, where the UI carried the
/// whole claim binding. Still accepted for one release so an older UI keeps
/// linking; new callers send an `enrollment_code` instead.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBeginRequest {
    endpoint: String,
    enrollment_id: String,
    tenant_id: String,
    expires_at: String,
    challenge: String,
    transfer_proof: String,
    display_label: String,
}

impl From<LegacyBeginRequest> for EnrollmentInput {
    fn from(request: LegacyBeginRequest) -> Self {
        Self {
            endpoint: request.endpoint,
            enrollment_id: request.enrollment_id,
            tenant_id: request.tenant_id,
            expires_at: request.expires_at,
            challenge: request.challenge,
            transfer_proof: request.transfer_proof,
            display_label: request.display_label,
        }
    }
}

/// Either accepted `cloud.begin` shape. The two are never mixed: an
/// `enrollment_code` alongside claim-binding fields is a malformed request,
/// not a hint to guess which half the caller meant.
enum BeginInput {
    Code(BeginRequest),
    Legacy(Box<LegacyBeginRequest>),
}

fn begin_input(params: &Value) -> Result<BeginInput, RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("cloud.begin params must be an object"))?;
    if object.contains_key("enrollment_code") {
        serde_json::from_value(params.clone())
            .map(BeginInput::Code)
            .map_err(invalid)
    } else {
        serde_json::from_value(params.clone())
            .map(|request| BeginInput::Legacy(Box::new(request)))
            .map_err(invalid)
    }
}
use nw_core::ipc::RpcError;

use crate::cloud::mcp_policy::Refusal;
use crate::cloud::remote_config::RemoteConfig;

/// A local assistant server's request (protected transport only).
pub const MCP_CALL: &str = "mcp.call";

/// An assistant refusal as a JSON-RPC error: its text, and `data` with
/// the stable `code` and, when a confirmation is needed, the
/// `request_hash` to confirm.
fn refusal_error(refusal: Refusal) -> RpcError {
    let mut data = json!({"code": refusal.code});
    if let (Some(hash), Some(map)) = (refusal.request_hash, data.as_object_mut()) {
        map.insert(
            "request_hash".into(),
            json!(crate::cloud::link::device_trust::wire::b64(&hash)),
        );
    }
    RpcError {
        code: -32000,
        message: refusal.to_string(),
        data: Some(data),
    }
}

pub struct CloudHandler {
    node: Mutex<CloudNode>,
    publisher: Option<std::sync::Arc<PublisherSupervisor>>,
    backup: Option<std::sync::Arc<super::backup::BackupStatus>>,
    /// What runs a local assistant's `mcp.call`, under the same checks as
    /// the portal's.
    assistant: Option<std::sync::Arc<RemoteConfig>>,
}

impl CloudHandler {
    pub fn new(node: CloudNode) -> Self {
        Self {
            node: Mutex::new(node),
            publisher: None,
            backup: None,
            assistant: None,
        }
    }

    /// Serve `mcp.call` with `remote`.
    pub fn with_assistant(mut self, remote: std::sync::Arc<RemoteConfig>) -> Self {
        self.assistant = Some(remote);
        self
    }

    pub fn with_backup_status(
        mut self,
        status: std::sync::Arc<super::backup::BackupStatus>,
    ) -> Self {
        self.backup = Some(status);
        self
    }

    pub fn with_publisher(mut self, publisher: std::sync::Arc<PublisherSupervisor>) -> Self {
        self.publisher = Some(publisher);
        self
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "cloud.status" => self.report(&*self.node.lock().await),
            // Cloud Backup: which cameras are copied live, how far behind, why not.
            "cloud.backup_status" => {
                let report = self
                    .backup
                    .as_ref()
                    .map(|status| status.report())
                    .unwrap_or_default();
                serde_json::to_value(report).map_err(|e| RpcError::internal(e.to_string()))
            }
            "cloud.begin" | "cloud.claim" => {
                // Shape errors are decided before the node is touched, so a
                // malformed request can never half-start a link.
                let input = begin_input(params)?;
                let mut node = self.node.lock().await;
                match input {
                    BeginInput::Code(request) => {
                        node.begin_with_code(&request.enrollment_code, request.display_label)
                            .await
                    }
                    BeginInput::Legacy(request) => node.begin_legacy((*request).into()).await,
                }
                .map_err(cloud_error)?;
                // Linking is one step for the operator: confirm the claim the
                // cloud just accepted right away.
                node.confirm_remote().await.map_err(cloud_error)?;
                self.report(&node)
            }
            // Finishes a link whose claim was accepted but whose confirmation
            // did not complete (for example, the network dropped in between).
            // It carries no parameters: the node signs from its saved state.
            "cloud.confirm" if params.as_object().is_some_and(serde_json::Map::is_empty) => {
                let mut node = self.node.lock().await;
                node.confirm_remote().await.map_err(cloud_error)?;
                self.report(&node)
            }
            "cloud.unlink" => {
                self.node.lock().await.unlink_local().map_err(cloud_error)?;
                if let Some(publisher) = &self.publisher {
                    publisher.cancel_all().await;
                }
                Ok(json!({"unlinked":true}))
            }
            "cloud.check_in" | "cloud.rotation_check_in" => {
                self.node
                    .lock()
                    .await
                    .check_in_once()
                    .await
                    .map_err(cloud_error)?;
                Ok(json!({"checked_in":true}))
            }
            m if m.starts_with("cloud.devices.") => self.devices(m, params).await,
            // Boxed: it runs requests through the IPC handler that calls this.
            MCP_CALL => Box::pin(self.mcp_call(params)).await,
            _ => Err(RpcError::method_not_found()),
        }
    }

    /// `mcp.call` `{"device_id","method","params"?}`: a request of the
    /// assistant device `device_id` from a local assistant server. The
    /// assistant must be on the device list of the current link; the
    /// request goes through the same allowlist, policy, confirmation,
    /// limits, projection and audit as one through the cloud (source
    /// `local`). A refusal is an error with `data: {"code",
    /// "request_hash"?}`.
    async fn mcp_call(&self, params: &Value) -> Result<Value, RpcError> {
        let remote = self
            .assistant
            .clone()
            .ok_or_else(RpcError::method_not_found)?;
        let map = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
        if let Some(unknown) = map
            .keys()
            .find(|key| !["device_id", "method", "params"].contains(&key.as_str()))
        {
            return Err(RpcError::invalid_params(format!(
                "unknown parameter {unknown}"
            )));
        }
        let text = |key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty() && text.len() <= 128)
                .ok_or_else(|| RpcError::invalid_params(format!("{key} must be text")))
        };
        let device_id = text("device_id")?;
        let method = text("method")?;
        let request = match map.get("params") {
            None | Some(Value::Null) => serde_json::Map::new(),
            Some(Value::Object(request)) => request.clone(),
            Some(_) => return Err(RpcError::invalid_params("params must be an object")),
        };
        let actor = {
            let node = self.node.lock().await;
            node.with_devices(|devices, link, now, at| {
                devices.admit_local_assistant(link, device_id, method, &request, now, at)
            })
            .map_err(cloud_error)?
        }
        .map_err(refusal_error)?;
        remote
            .execute_assistant(method, &Value::Object(request), &actor)
            .await
            .map_err(refusal_error)
    }

    /// The approved browsers and phones of the current link, for a local
    /// admin (`crate::accounts::access`: unlisted methods need an admin).
    ///
    /// - `cloud.devices.list` `{}`: `{"fingerprint","list","seq","problem",
    ///   "devices":[...],"pairing"}`.
    /// - `cloud.devices.pair_code` `{"kind"?: "browser"|"phone", "role"?:
    ///   "viewer"|"admin"|"owner"}`: a new pairing code (10 minutes, replaces
    ///   any active one); without a role the first device is an owner and
    ///   later ones viewers. `{"code","qr_url","qr_svg","qr_terminal","role",
    ///   "kind","expires_in_secs","fingerprint"}`; `qr_terminal` is the QR
    ///   code as Unicode half blocks, for a terminal.
    /// - `cloud.devices.pair_cancel` `{}`.
    /// - `cloud.devices.revoke` `{"device_id"}` or `{"pub"}` (a key never on
    ///   the list is kept out for good).
    /// - `cloud.devices.set_role` `{"device_id","role"}`.
    /// - `cloud.devices.add_assistant` `{"pub","label","policy","expires_at"
    ///   | "expires_in_days","role"?,"user_id"?}`: a limited assistant
    ///   (`kind: "mcp"`), at most 30 days.
    /// - `cloud.devices.set_policy` `{"device_id","policy"}`: an assistant's
    ///   policy.
    /// - `cloud.devices.reset` `{}`: a new, empty list; every browser and
    ///   phone is paired again.
    async fn devices(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let params = params
            .as_object()
            .cloned()
            .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
        let allowed: &[&str] = match method {
            "cloud.devices.list" | "cloud.devices.pair_cancel" | "cloud.devices.reset" => &[],
            "cloud.devices.pair_code" => &["kind", "role"],
            "cloud.devices.revoke" => &["device_id", "pub"],
            "cloud.devices.set_role" => &["device_id", "role"],
            "cloud.devices.add_assistant" => &[
                "pub",
                "label",
                "policy",
                "expires_at",
                "expires_in_days",
                "role",
                "user_id",
            ],
            "cloud.devices.set_policy" => &["device_id", "pub", "policy"],
            _ => return Err(RpcError::method_not_found()),
        };
        if let Some(unknown) = params.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(RpcError::invalid_params(format!(
                "unknown parameter {unknown}"
            )));
        }
        let node = self.node.lock().await;
        let result = match method {
            "cloud.devices.list" => node.with_devices(|devices, link, now, at| {
                Ok::<_, CloudError>(devices.local_list(link, now, at))
            }),
            "cloud.devices.pair_code" => {
                let kind = match params.get("kind") {
                    None => DeviceKind::Browser,
                    Some(kind) => kind
                        .as_str()
                        .and_then(DeviceKind::parse)
                        .filter(|kind| kind.is_interactive())
                        .ok_or_else(|| RpcError::invalid_params("kind must be browser or phone"))?,
                };
                let role = match params.get("role") {
                    None => None,
                    Some(role) => {
                        Some(role.as_str().and_then(DeviceRole::parse).ok_or_else(|| {
                            RpcError::invalid_params("role must be viewer, admin or owner")
                        })?)
                    }
                };
                node.with_devices(|devices, link, now, at| {
                    devices.pair_code(link, role, kind, now, at)
                })
            }
            "cloud.devices.pair_cancel" => {
                node.with_devices(|devices, _, _, _| Ok::<_, CloudError>(devices.pair_cancel()))
            }
            "cloud.devices.revoke" => {
                node.with_devices(|devices, link, now, at| devices.revoke(link, &params, now, at))
            }
            "cloud.devices.set_role" => {
                node.with_devices(|devices, link, now, at| devices.set_role(link, &params, now, at))
            }
            "cloud.devices.add_assistant" => node.with_devices(|devices, link, now, at| {
                devices.add_assistant(link, &params, now, at)
            }),
            "cloud.devices.set_policy" => node
                .with_devices(|devices, link, now, at| devices.set_policy(link, &params, now, at)),
            _ => node.with_devices(|devices, link, now, at| devices.reset(link, now, at)),
        };
        result.and_then(|result| result).map_err(cloud_error)
    }

    fn report(&self, node: &CloudNode) -> Result<Value, RpcError> {
        let mut value = report(node)?;
        let sessions = self
            .publisher
            .as_ref()
            .map(|publisher| publisher.status())
            .unwrap_or_default();
        value.set(
            "media_publish",
            json!({
                "enabled": self.publisher.is_some(),
                "sessions": sessions,
            }),
        );
        Ok(value)
    }
}

/// The `cloud.*` methods the IPC serves (protected transport only): those of
/// the [`CloudHandler`] once the cloud runs, and `cloud.key_handover`.
///
/// A recorder that started without its cloud key (Windows, started at boot)
/// has no handler until the user's app hands the key over; until then every
/// other `cloud.*` method answers `method not found`, as when the cloud could
/// not start at all.
#[derive(Clone)]
pub struct CloudMethods {
    handler: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<CloudHandler>>>,
    handover: Option<std::sync::Arc<KeyHandover>>,
}

impl From<std::sync::Arc<CloudHandler>> for CloudMethods {
    fn from(handler: std::sync::Arc<CloudHandler>) -> Self {
        let slot = std::sync::OnceLock::new();
        let _ = slot.set(handler);
        Self {
            handler: std::sync::Arc::new(slot),
            handover: None,
        }
    }
}

impl CloudMethods {
    /// A cloud waiting for its key: `slot` is filled when `handover` starts it.
    pub fn waiting(
        slot: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<CloudHandler>>>,
        handover: std::sync::Arc<KeyHandover>,
    ) -> Self {
        Self {
            handler: slot,
            handover: Some(handover),
        }
    }

    pub async fn dispatch(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        if method == key_handover::METHOD {
            return match &self.handover {
                Some(handover) if self.handler.get().is_none() => handover.dispatch(params),
                // Has its key: a handover is never needed.
                _ => Ok(json!({"needed": false})),
            };
        }
        match self.handler.get() {
            Some(handler) => handler.dispatch(method, params).await,
            None => Err(RpcError::method_not_found()),
        }
    }
}

/// Every status-shaped reply carries the same fields, so a UI reading one
/// never has to guess whether a cloud is configured or an enrollment expired.
fn report(node: &CloudNode) -> Result<Value, RpcError> {
    // A poisoned state lock surfaces as a plain internal error: the caller
    // learns the request failed, never how the node stores its link.
    let status = node.report().map_err(cloud_error)?;
    serde_json::to_value(status).map_err(internal)
}

fn invalid(e: impl std::fmt::Display) -> RpcError {
    RpcError::invalid_params(e.to_string())
}
fn internal(e: impl std::fmt::Display) -> RpcError {
    RpcError::internal(e.to_string())
}
fn cloud_error(e: CloudError) -> RpcError {
    match e {
        CloudError::Invalid(_) | CloudError::State => invalid(e),
        // Nothing the caller sent is wrong: this installation has no cloud.
        CloudError::NotConfigured => internal(e),
        CloudError::Store(_)
        | CloudError::KeyUnavailable(_)
        | CloudError::Network(_)
        | CloudError::Refused(_)
        | CloudError::Declined(_)
        | CloudError::NotOffered(_) => internal(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn forged_boolean_and_capability_are_rejected_and_status_has_no_key_material() {
        let dir = std::env::temp_dir().join(format!("nw-cloud-ipc-{}", uuid::Uuid::new_v4()));
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());
        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();
        assert_eq!(status["phase"], "unlinked");
        assert_eq!(status["media_publish"]["enabled"], false);
        assert_eq!(status["media_publish"]["sessions"], json!({}));
        assert!(!status.to_string().contains("key"));
        let error = handler
            .dispatch("cloud.confirm", &json!({"locally_confirmed":true}))
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601);
        let error = handler
            .dispatch(
                "cloud.confirm",
                &json!({"confirmation_capability":"forged"}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601);
        let _ = std::fs::remove_dir_all(dir);
    }

    const TENANT: &str = "6ba7b811-9dad-11d1-80b4-00c04fd430c8";
    const ENROLLMENT: &str = "6ba7b810-9dad-11d1-80b4-00c04fd430c8";
    const PROOF: &str = "KFPtAkVSlNOLCOT1Rdp634jsz4foAMaBcKzXXZBPZi0";

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("nw-cloud-ipc-{}", uuid::Uuid::new_v4()))
    }

    fn code() -> String {
        format!("{TENANT}.{ENROLLMENT}.{PROOF}")
    }

    #[tokio::test]
    async fn begin_takes_only_an_enrollment_code_and_a_node_name() {
        let dir = temp_dir();
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());
        for params in [
            json!({"enrollment_code": "not-a-code", "display_label": "Front office"}),
            json!({"enrollment_code": "a.b.c"}),
            json!({"endpoint": "https://cloud.example.com", "enrollment_code": "a.b.c", "display_label": "x"}),
        ] {
            let error = handler.dispatch("cloud.begin", &params).await.unwrap_err();
            assert_eq!(error.code, -32602, "{params}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn status_shaped_responses_carry_the_cloud_configuration_state() {
        let dir = temp_dir();
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());

        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();

        assert_eq!(status["cloud_configured"], json!(false));
        assert_eq!(status["cloud_endpoint"], Value::Null);
        assert_eq!(status["pending_expired"], json!(false));
        assert_eq!(status["phase"], "unlinked");
        // The recorder's fingerprint (shown when a browser is paired) and
        // the approved devices, none while not linked.
        let fingerprint = status["fingerprint"].as_str().unwrap();
        assert_eq!(fingerprint.split('-').count(), 4, "{fingerprint}");
        assert!(fingerprint.split('-').all(|group| group.len() == 5));
        assert_eq!(
            status["devices"],
            json!({"count": 0, "owners": 0, "problem": null})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn approved_device_methods_take_strict_params_and_need_a_link() {
        let dir = temp_dir();
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());
        for (method, params) in [
            ("cloud.devices.list", json!({"all": true})),
            ("cloud.devices.list", json!([])),
            ("cloud.devices.pair_code", json!({"kind": "recovery"})),
            ("cloud.devices.pair_code", json!({"kind": "mcp"})),
            ("cloud.devices.pair_code", json!({"role": "superuser"})),
            (
                "cloud.devices.revoke",
                json!({"device_id": "x", "user_id": "y"}),
            ),
            (
                "cloud.devices.set_role",
                json!({"device_id": "x", "role": "admin", "by": "z"}),
            ),
            ("cloud.devices.reset", json!({"confirm": true})),
            (
                "cloud.devices.add_assistant",
                json!({"pub": "x", "label": "a", "policy": {}, "by": "z"}),
            ),
            (
                "cloud.devices.set_policy",
                json!({"device_id": "x", "policy": {}, "role": "owner"}),
            ),
        ] {
            let error = handler.dispatch(method, &params).await.unwrap_err();
            assert_eq!(error.code, -32602, "{method} {params}");
        }
        // No assistant runner attached: `mcp.call` is not served.
        let error = handler
            .dispatch(
                "mcp.call",
                &json!({"device_id": "x", "method": "camera.list"}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601);
        let error = handler
            .dispatch("cloud.devices.approve", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601);
        // Well formed, but there is no link and so no list.
        for (method, params) in [
            ("cloud.devices.list", json!({})),
            (
                "cloud.devices.pair_code",
                json!({"kind": "phone", "role": "viewer"}),
            ),
            ("cloud.devices.pair_cancel", json!({})),
            ("cloud.devices.revoke", json!({"device_id": "x"})),
            (
                "cloud.devices.set_role",
                json!({"device_id": "x", "role": "admin"}),
            ),
            ("cloud.devices.reset", json!({})),
            (
                "cloud.devices.add_assistant",
                json!({"pub": "x", "label": "a", "policy": {}, "expires_in_days": 1}),
            ),
            (
                "cloud.devices.set_policy",
                json!({"device_id": "x", "policy": {}}),
            ),
        ] {
            let error = handler.dispatch(method, &params).await.unwrap_err();
            assert_eq!(error.code, -32602, "{method}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_assistant_refusal_carries_its_code_and_request_hash() {
        let error = refusal_error(crate::cloud::mcp_policy::confirmation_required(
            "camera.remove",
            &serde_json::Map::new(),
        ));
        assert_eq!(error.code, -32000);
        let data = error.data.unwrap();
        assert_eq!(data["code"], "confirmation_required");
        assert_eq!(data["request_hash"].as_str().unwrap().len(), 43);
        assert!(error.message.starts_with("confirmation_required: "));
        let error = refusal_error(crate::cloud::mcp_policy::Refusal::new(
            crate::cloud::mcp_policy::POLICY_DENIED,
            "no",
        ));
        assert_eq!(error.data.unwrap(), json!({"code": "policy_denied"}));
    }

    fn legacy_request(endpoint: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "enrollment_id": ENROLLMENT,
            "tenant_id": TENANT,
            "expires_at": "2099-01-01T00:00:00Z",
            "challenge": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "transfer_proof": "one-time-proof",
            "display_label": "Front office"
        })
    }

    fn configured_handler(dir: &std::path::Path, endpoint: &str) -> CloudHandler {
        let options = crate::cloud::link::CloudOptions {
            endpoint: Some(endpoint.to_owned()),
            ..crate::cloud::link::CloudOptions::default()
        };
        CloudHandler::new(CloudNode::open_with_options(dir.to_path_buf(), options).unwrap())
    }

    #[tokio::test]
    async fn the_previous_begin_request_shape_still_links_for_one_release() {
        let dir = temp_dir();
        let handler = configured_handler(&dir, "https://cloud.example.test");

        // There is no such cloud, so the call fails on the network; the point is
        // that the deprecated shape is still accepted and the claim is prepared.
        assert!(handler
            .dispatch("cloud.begin", &legacy_request("https://cloud.example.test"))
            .await
            .is_err());

        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();
        assert_eq!(status["phase"], "awaiting_claim");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_legacy_request_cannot_link_this_node_to_a_cloud_of_its_own_choosing() {
        let dir = temp_dir();
        let handler = configured_handler(&dir, "https://cloud.example.test");

        let error = handler
            .dispatch(
                "cloud.claim",
                &legacy_request("https://attacker.example.net"),
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, -32602);
        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();
        assert_eq!(status["phase"], "unlinked");
        assert_eq!(status["endpoint"], Value::Null);
        // The UI is still told what it can do instead of being left blank.
        assert_eq!(status["cloud_configured"], json!(true));
        assert_eq!(status["new_link_configured"], json!(true));
        assert_eq!(
            status["cloud_endpoint"],
            json!("https://cloud.example.test")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_legacy_request_to_an_unconfigured_node_persists_nothing() {
        let dir = temp_dir();
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());

        let error = handler
            .dispatch(
                "cloud.begin",
                &legacy_request("https://attacker.example.net"),
            )
            .await
            .unwrap_err();

        assert_eq!(error.code, -32603);
        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();
        assert_eq!(status["phase"], "unlinked");
        assert_eq!(status["endpoint"], Value::Null);
        assert_eq!(status["cloud_configured"], json!(false));
        assert_eq!(status["new_link_configured"], json!(false));
        assert_eq!(status["cloud_endpoint"], Value::Null);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn begin_refuses_params_that_mix_or_omit_both_request_shapes() {
        let dir = temp_dir();
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());
        for params in [
            json!({}),
            json!("enrollment-code"),
            json!([code()]),
            json!({"enrollment_code": code(), "enrollment_id": ENROLLMENT, "display_label": "x"}),
            json!({"enrollment_id": ENROLLMENT, "tenant_id": TENANT}),
        ] {
            let error = handler.dispatch("cloud.begin", &params).await.unwrap_err();
            assert_eq!(error.code, -32602, "{params}");
        }
        let status = handler.dispatch("cloud.status", &json!({})).await.unwrap();
        assert_eq!(status["phase"], "unlinked");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[tokio::test]
    async fn there_are_no_confirmation_side_methods() {
        let dir = std::env::temp_dir().join(format!("nw-cloud-ipc-{}", uuid::Uuid::new_v4()));
        let handler = CloudHandler::new(CloudNode::open(dir.clone()).unwrap());
        for method in ["cloud.confirmation.request", "cloud.confirmation.approve"] {
            let error = handler.dispatch(method, &json!({})).await.unwrap_err();
            assert_eq!(error.code, -32601);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
