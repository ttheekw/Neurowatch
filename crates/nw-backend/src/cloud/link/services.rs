//! Hosted services: which of NeuroWatch's services this recorder should use.
//!
//! `POST v1/nodes/{node}/service-tickets` with the usual signed proof
//! (operation `service_tickets`). The portal chooses an instance and signs a
//! short-lived ticket for each service; a service absent from the reply is
//! one this recorder may no longer use.
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use time::Duration as TimeDuration;

use super::backup::{usable_address, valid_name};
use super::{
    fmt_time, sign_value, without_signature, CloudError, CloudNode, LinkPhase, Result,
    NODE_AUDIENCE,
};
use nw_core::json::ValueExt;

pub const SERVICE_TICKETS_OPERATION: &str = "service_tickets";
pub const HOSTED_HEALTH_OPERATION: &str = "hosted_health";
pub const SMART_STREAMS_OPERATION: &str = "smart_streams";
pub const BACKUP_SERVICE: &str = "backup_ingest";
const MAX_TICKET_BYTES: usize = 64 * 1024;
const MAX_SERVICES: usize = 32;
const MAX_CAMERAS: usize = 1024;
const MAX_HEALTH_BYTES: usize = 64 * 1024;
const MAX_SMART_BYTES: usize = 1024 * 1024;
const MAX_PERMISSIONS: usize = 16;
/// The highest part number taken (a recorder is split into a few parts).
pub const MAX_PART: u32 = 31;
/// A reply this recent answers the backup loop and the services loop alike.
const FRESH: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ServiceEndpoint {
    #[serde(default)]
    pub quic: Option<String>,
    #[serde(default)]
    pub tcp: Option<String>,
    #[serde(default)]
    pub tls: Option<String>,
}

/// A service this recorder should use.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServiceEntry {
    pub service: String,
    /// The instance's name, also its TLS name.
    pub instance: String,
    pub endpoint: ServiceEndpoint,
    /// The instance's own key (hex): what it must prove it holds.
    #[serde(default)]
    pub public_key: Option<String>,
    /// A development instance's CA (PEM): debug builds only.
    #[serde(default)]
    pub ca_pem: Option<String>,
    pub ticket: String,
    /// A hosted plugin's cameras: the ones its ticket names.
    #[serde(default)]
    pub cameras: Vec<String>,
    /// A hosted plugin's name in the portal's catalog, shown in place of its id.
    #[serde(default)]
    pub label: Option<String>,
    /// What NeuroWatch approves for this hosted instance (the catalog's
    /// `permissions`), so the plugin never waits for approval for these.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Which part of a pool this entry is (C9): the portal sends one entry
    /// per part, each with that part's cameras. Absent: part 0.
    #[serde(default)]
    pub part: u32,
    /// The pool container serving this part (informational: a change of
    /// container is only a new endpoint).
    #[serde(default)]
    pub container: Option<String>,
}

/// What the portal said, with each entry that could not be used set aside
/// (one bad entry never stops the others).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServicesReply {
    pub entries: Vec<ServiceEntry>,
    pub problems: Vec<ServiceProblem>,
}

/// An entry of the portal's reply that was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProblem {
    /// The service it named, when it could be read that far.
    pub service: Option<String>,
    pub detail: String,
}

pub type ServicesCache = std::sync::Mutex<Option<(Instant, ServicesReply)>>;

/// Why an entry cannot be used, if it cannot.
fn check_entry(entry: &mut ServiceEntry) -> std::result::Result<(), &'static str> {
    if entry.ticket.is_empty() || entry.ticket.len() > MAX_TICKET_BYTES {
        return Err("ticket");
    }
    if entry.service.is_empty() || entry.service.len() > 64 || !valid_name(&entry.instance) {
        return Err("name");
    }
    if entry.cameras.len() > MAX_CAMERAS || entry.cameras.iter().any(|id| id.len() > 64) {
        return Err("cameras");
    }
    if entry.part > MAX_PART
        || entry.container.as_deref().is_some_and(|id| {
            id.is_empty()
                || id.len() > 64
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
    {
        return Err("part");
    }
    if entry.permissions.len() > MAX_PERMISSIONS || entry.permissions.iter().any(|p| p.len() > 32) {
        return Err("permissions");
    }
    let addresses = [
        &entry.endpoint.quic,
        &entry.endpoint.tcp,
        &entry.endpoint.tls,
    ];
    if addresses.iter().all(|address| address.is_none())
        || addresses.into_iter().flatten().any(|a| !usable_address(a))
    {
        return Err("address");
    }
    if entry
        .public_key
        .as_deref()
        .is_some_and(|key| nw_service_protocol::verifying_key(key).is_none())
    {
        return Err("public key");
    }
    if !cfg!(debug_assertions) {
        entry.ca_pem = None;
    }
    Ok(())
}

/// The portal's reply. A reply that is not a list of services, or lists too
/// many, is refused; an entry that can't be read is skipped and reported, and
/// the rest are used.
pub fn parse_services_reply(reply: &Value) -> Result<ServicesReply> {
    let invalid =
        |what: &str| CloudError::Network(format!("invalid service tickets reply: {what}"));
    let services = reply
        .get("services")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("no services"))?;
    if services.len() > MAX_SERVICES {
        return Err(invalid("too many services"));
    }
    let mut parsed = ServicesReply::default();
    for raw in services {
        let service = raw
            .get("service")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty() && name.len() <= 64)
            .map(str::to_owned);
        let problem = |detail: String| ServiceProblem {
            service: service.clone(),
            detail,
        };
        match serde_json::from_value::<ServiceEntry>(raw.clone()) {
            Ok(mut entry) => match check_entry(&mut entry) {
                Ok(()) => parsed.entries.push(entry),
                Err(what) => parsed.problems.push(problem(format!("unusable {what}"))),
            },
            Err(error) => parsed
                .problems
                .push(problem(format!("unreadable: {error}"))),
        }
    }
    Ok(parsed)
}

impl CloudNode {
    /// What the portal says this recorder should use now.
    pub async fn hosted_services(&self) -> Result<Vec<ServiceEntry>> {
        Ok(self.hosted_services_checked().await?.entries)
    }

    /// Forget the reply kept for [`FRESH`]: the link changed.
    pub fn forget_services(&self) {
        if let Ok(mut cached) = self.services.lock() {
            *cached = None;
        }
    }

    /// [`Self::hosted_services`], with the entries that were skipped.
    pub async fn hosted_services_checked(&self) -> Result<ServicesReply> {
        let recent = self.services.lock().ok().and_then(|cached| {
            cached
                .as_ref()
                .filter(|(at, _)| at.elapsed() < FRESH)
                .map(|(_, reply)| reply.clone())
        });
        if let Some(reply) = recent {
            return Ok(reply);
        }
        let outcome = self.request_services().await;
        self.note(&outcome);
        let reply = outcome?;
        if let Ok(mut cached) = self.services.lock() {
            *cached = Some((Instant::now(), reply.clone()));
        }
        Ok(reply)
    }

    /// Report the hosted plugins' trouble as this recorder sees it (C10): the
    /// whole current state, `{"troubles": [...]}`; an empty list clears it.
    /// Over the node WebSocket when it is up, else HTTP.
    /// Tell the portal which combined streams there are, as `report`
    /// ([`crate::cloud::smart_streams`]). A portal that does not take them
    /// answers [`CloudError::NotOffered`], which says nothing about the link.
    pub async fn push_smart_streams(&self, report: &Value) -> Result<()> {
        let report_json =
            serde_json::to_string(report).map_err(|e| CloudError::Invalid(e.to_string()))?;
        if report_json.len() > MAX_SMART_BYTES {
            return Err(CloudError::Invalid("too many combined streams".into()));
        }
        let (endpoint, key, status) = {
            let i = self.lock()?;
            (
                i.active_endpoint()?,
                i.key.clone(),
                i.persisted.status.clone(),
            )
        };
        if status.phase != LinkPhase::Linked {
            return Err(CloudError::State);
        }
        let client = self.control_client(&endpoint).await?;
        let operation = SMART_STREAMS_OPERATION;
        let challenge = self
            .node_challenge_noting(&client, &endpoint, &key, &status, operation, false)
            .await
            .map_err(|error| match error {
                // Over plain HTTPS an older portal refuses the challenge of an
                // operation it does not know, as `device_ops` explains.
                CloudError::Refused(_) if client.is_some() => {
                    CloudError::NotOffered(operation.to_owned())
                }
                other => other,
            })?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let issued = self.clock.now();
        let mut body = json!({
            "protocol_version":1,"tenant_id":status.tenant_id,"node_id":node_id,
            "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
            "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
            "challenge":challenge,"report_json":report_json,"signature":""
        });
        body.set(
            "signature",
            Value::String(sign_value(&key, &without_signature(&body))?),
        );
        let url = endpoint.join(&format!("v1/nodes/{node_id}/smart-streams"))?;
        let answer = self
            .control_post_json_noting(&endpoint, &client, url, &body, false)
            .await?;
        self.mark_contact();
        if answer.at("accepted").as_bool() == Some(true) {
            Ok(())
        } else {
            Err(CloudError::Network("invalid smart streams response".into()))
        }
    }

    pub async fn push_hosted_health(&self, report: &Value) -> Result<()> {
        let outcome = self.request_hosted_health(report).await;
        self.note(&outcome);
        outcome
    }

    async fn request_hosted_health(&self, report: &Value) -> Result<()> {
        let report_json =
            serde_json::to_string(report).map_err(|e| CloudError::Invalid(e.to_string()))?;
        if report_json.len() > MAX_HEALTH_BYTES {
            return Err(CloudError::Invalid("hosted health report too large".into()));
        }
        let (endpoint, key, status) = {
            let i = self.lock()?;
            (
                i.active_endpoint()?,
                i.key.clone(),
                i.persisted.status.clone(),
            )
        };
        if status.phase != LinkPhase::Linked {
            return Err(CloudError::State);
        }
        let client = self.control_client(&endpoint).await?;
        let challenge = self
            .node_challenge(&client, &endpoint, &key, &status, HOSTED_HEALTH_OPERATION)
            .await?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let issued = self.clock.now();
        let mut body = json!({
            "protocol_version":1,"tenant_id":status.tenant_id,"node_id":node_id,
            "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
            "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
            "challenge":challenge,"report_json":report_json,"signature":""
        });
        body.set(
            "signature",
            Value::String(sign_value(&key, &without_signature(&body))?),
        );
        let url = endpoint.join(&format!("v1/nodes/{node_id}/hosted-health"))?;
        let response = self
            .control_post_json(&endpoint, &client, url, &body)
            .await?;
        self.mark_contact();
        if response.at("accepted").as_bool() == Some(true) {
            Ok(())
        } else {
            Err(CloudError::Network("invalid hosted health response".into()))
        }
    }

    async fn request_services(&self) -> Result<ServicesReply> {
        let (endpoint, key, status) = {
            let i = self.lock()?;
            (
                i.active_endpoint()?,
                i.key.clone(),
                i.persisted.status.clone(),
            )
        };
        if status.phase != LinkPhase::Linked {
            return Err(CloudError::State);
        }
        let client = self.control_client(&endpoint).await?;
        let challenge = self
            .node_challenge(&client, &endpoint, &key, &status, SERVICE_TICKETS_OPERATION)
            .await?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let issued = self.clock.now();
        let mut proof = json!({
            "protocol_version":1,"tenant_id":status.tenant_id,"node_id":node_id,
            "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
            "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
            "challenge":challenge,"signature":""
        });
        proof.set(
            "signature",
            Value::String(sign_value(&key, &without_signature(&proof))?),
        );
        let url = endpoint.join(&format!("v1/nodes/{node_id}/service-tickets"))?;
        let response = self
            .control_post_json(&endpoint, &client, url, &proof)
            .await?;
        self.mark_contact();
        parse_services_reply(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(entry: Value) -> Value {
        json!({"services": [entry]})
    }
    fn entry() -> Value {
        json!({"service": "nw.counter", "instance": "counter-1.example.test",
               "endpoint": {"quic": "counter-1.example.test:443"}, "public_key": "ab".repeat(32), "ticket": "a.b"})
    }

    #[test]
    fn an_entry_is_read() {
        let mut key = [0u8; 32];
        key[0] = 1;
        let mut good = entry();
        good["public_key"] = json!(nw_service_protocol::hex(
            ed25519_dalek::SigningKey::from_bytes(&key)
                .verifying_key()
                .as_bytes()
        ));
        good["permissions"] = json!(["video", "audio"]);
        let got = parse_services_reply(&reply(good)).unwrap();
        assert_eq!(
            got.entries[0].endpoint.quic.as_deref(),
            Some("counter-1.example.test:443")
        );
        assert_eq!(got.entries[0].permissions, ["video", "audio"]);
        assert!(got.problems.is_empty());
        assert_eq!(
            parse_services_reply(&json!({"services": []})).unwrap(),
            ServicesReply::default()
        );
        assert!(parse_services_reply(&json!({})).is_err());
        assert!(parse_services_reply(&json!({"services": {}})).is_err());
    }

    fn good_entry() -> Value {
        let mut key = [0u8; 32];
        key[0] = 1;
        let mut good = entry();
        good["public_key"] = json!(nw_service_protocol::hex(
            ed25519_dalek::SigningKey::from_bytes(&key)
                .verifying_key()
                .as_bytes()
        ));
        good
    }

    #[test]
    fn anything_unusable_is_skipped_and_reported_alone() {
        for (field, bad) in [
            ("instance", json!("a b")),
            ("ticket", json!("")),
            ("endpoint", json!({})),
            ("endpoint", json!({"quic": "no-port"})),
            ("public_key", json!("zz")),
            ("cameras", json!("not a list")),
            ("permissions", json!("video")),
            ("ticket", json!(7)),
        ] {
            let mut candidate = good_entry();
            candidate[field] = bad.clone();
            let mut other = good_entry();
            other["service"] = json!("nw.other");
            let got = parse_services_reply(&json!({"services": [candidate, other]})).unwrap();
            assert_eq!(got.entries.len(), 1, "{field}: {bad}");
            assert_eq!(got.entries[0].service, "nw.other");
            assert_eq!(got.problems.len(), 1, "{field}: {bad}");
            assert_eq!(got.problems[0].service.as_deref(), Some("nw.counter"));
        }
        // An entry that is not even an object is reported without a name.
        let got = parse_services_reply(&json!({"services": [3, good_entry()]})).unwrap();
        assert_eq!(got.entries.len(), 1);
        assert_eq!(got.problems[0].service, None);
    }
}
