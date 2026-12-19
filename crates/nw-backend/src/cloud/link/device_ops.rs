//! Device-list changes the web portal made while this recorder was offline,
//! taken from NeuroWatch Cloud's queue (see [`super::device_trust::queue`]).
//!
//! A pass pulls the operations kept for the current list with a signed
//! proof (`device_ops_pull`), applies them like `devices.apply`
//! ([`super::devices::DeviceTrust::apply_queued`]) and sends the answers
//! back (`device_ops_result`), then pulls again while a full batch came, at
//! most [`MAX_PULLS_PER_PASS`] times: a cloud that keeps sending cannot hold
//! the recorder in a loop. Nothing is pulled while the list is rolled back,
//! damaged or unavailable, so no operation is answered that was not
//! applied.
//!
//! Within a pull the signed operations are applied first, then the
//! relay's. When the signed ones fill their batch, more may wait in the
//! next pull, so the relay's are held (neither applied nor answered) and
//! the pass pulls again at once: a relay removal or lowered role never
//! overtakes an older signed operation. A change that could not be stored
//! stops the pass instead, with it and everything after it held.
//!
//! Both requests carry the list's signed `device_trust` (`{"rn","sealing",
//! "head"}`, as the configuration pull does) inside the signed proof when
//! the list can be used: the pull the head before the batch, the answers
//! the head right after it. So the portal sees at once when a recorder's
//! list went back to an earlier `seq` (a restored disk image takes the
//! database and `devices.anchor` back together, which the recorder cannot
//! tell), and can send again the removals it had already had accepted;
//! they are checked and applied as new ones.
//!
//! Passes run on their own loop: when the link comes up or reconnects,
//! when the portal wakes the recorder with `config_pull` (as it does when
//! it queues an operation), after a local reset of the list, and otherwise
//! every [`DEVICE_OPS_FALLBACK`], never closer than [`DEVICE_OPS_MIN_GAP`].
//! When a pass changes the list, the configuration loop is woken, so the
//! next configuration pull carries the new head statement to the portal.
//!
//! The portal takes these two requests over HTTPS only (its control
//! WebSocket has no such methods); their challenges go the usual way, so a
//! portal whose WebSocket does not list the operations is not asked. A
//! portal without them (404 or 405, not offered, or a challenge refused
//! for these operations over HTTPS) is asked again only after
//! [`DEVICE_OPS_UNSUPPORTED_RETRY`]; no failure here touches the other
//! loops or the link's standing.

use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use nw_core::json::ValueExt;
use serde_json::{json, Value};
use time::{Duration as TimeDuration, OffsetDateTime};

use super::device_trust::methods::OpResult;
use super::device_trust::queue::{self, PulledOps};
use super::device_trust::ListId;
use super::{
    fmt_time, post_json, post_no_content, resolved_client, rest, sign_value, without_signature,
    CloudError, CloudNode, CloudStatus, LinkPhase, Result, NODE_AUDIENCE,
};

pub const DEVICE_OPS_PULL_OPERATION: &str = "device_ops_pull";
pub const DEVICE_OPS_RESULT_OPERATION: &str = "device_ops_result";

/// Most pulls in one pass (each at most 16 signed and 16 relay operations).
pub const MAX_PULLS_PER_PASS: usize = 4;
/// Passes start at least this far apart, however often the portal wakes
/// the recorder: at most 36 pulls (and as many reports) in any two minutes,
/// inside the cloud's allowance of 40 of each.
pub const DEVICE_OPS_MIN_GAP: Duration = Duration::from_secs(15);
/// The cloud's allowance of each request in [`ALLOWANCE_WINDOW_SECS`].
const CLOUD_ALLOWANCE: u64 = 40;
const ALLOWANCE_WINDOW_SECS: u64 = 120;
const _: () = assert!(
    MAX_PULLS_PER_PASS as u64 * (ALLOWANCE_WINDOW_SECS / DEVICE_OPS_MIN_GAP.as_secs() + 1)
        <= CLOUD_ALLOWANCE
);
/// A pass at least this often, for a wake-up that was lost or a cloud that
/// sends none.
pub const DEVICE_OPS_FALLBACK: Duration = Duration::from_secs(60);
/// Wait before asking a cloud that does not keep operations again.
pub const DEVICE_OPS_UNSUPPORTED_RETRY: Duration = Duration::from_secs(300);
/// Longest one pass may take (each request is bounded on its own as well).
const DEVICE_OPS_PASS_BUDGET: Duration = Duration::from_secs(120);

/// How a pass went.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceOpsPass {
    /// Pulls made.
    pub pulls: usize,
    /// Operations received.
    pub received: usize,
    /// Answers sent.
    pub reported: usize,
    /// Operations neither applied nor answered (the cloud sends them
    /// again): after a failure to store, or the relay's held behind a full
    /// batch of signed ones.
    pub held: usize,
    /// Whether the list changed.
    pub changed: bool,
    /// The last pull was a full batch: more may be waiting.
    pub more: bool,
    /// Why nothing was pulled: the list's problem (`rolled_back`,
    /// `damaged`, `unavailable`).
    pub skipped: Option<&'static str>,
}

/// The loop's timings (shorter in tests).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pacing {
    pub min_gap: Duration,
    pub fallback: Duration,
    pub unsupported_retry: Duration,
    pub budget: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            min_gap: DEVICE_OPS_MIN_GAP,
            fallback: DEVICE_OPS_FALLBACK,
            unsupported_retry: DEVICE_OPS_UNSUPPORTED_RETRY,
            budget: DEVICE_OPS_PASS_BUDGET,
        }
    }
}

/// A signed node proof for `operation`'s request, carrying `field` and,
/// when there is one, the list's `device_trust` (both signed with the rest).
pub(crate) fn device_ops_body(
    key: &SigningKey,
    status: &CloudStatus,
    challenge: &str,
    field: &str,
    value: Value,
    device_trust: Option<Value>,
    issued: OffsetDateTime,
) -> Result<Value> {
    let mut body = json!({
        "protocol_version":1,"tenant_id":status.tenant_id,"node_id":status.node_id,
        "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
        "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
        "challenge":challenge,"signature":""
    });
    body.set(field, value);
    if let Some(device_trust) = device_trust {
        body.set("device_trust", device_trust);
    }
    body.set(
        "signature",
        Value::String(sign_value(key, &without_signature(&body))?),
    );
    Ok(body)
}

/// Whether `error` says the cloud does not keep device operations.
pub(crate) fn is_unsupported(error: &CloudError) -> bool {
    match error {
        CloudError::NotOffered(_) => true,
        CloudError::Network(message) => {
            message == "HTTP 404 Not Found" || message == "HTTP 405 Method Not Allowed"
        }
        _ => false,
    }
}

impl CloudNode {
    /// Send a signed `device_ops_*` request carrying `field` (and
    /// `device_trust`, when there is one) to `path` over HTTPS, with its
    /// challenge taken the usual way but without a say in the link's
    /// standing.
    async fn device_ops_request(
        &self,
        operation: &str,
        path: &str,
        field: &str,
        value: Value,
        device_trust: Option<Value>,
        expect_content: bool,
    ) -> Result<Value> {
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
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let control = self.control_client(&endpoint).await?;
        let challenge = self
            .node_challenge_noting(&control, &endpoint, &key, &status, operation, false)
            .await
            .map_err(|error| match error {
                // Over plain HTTPS a portal that does not keep these
                // operations refuses their challenge: the operation is not
                // offered, the node is not refused (the other loops,
                // which still note their own outcomes, say whether it is).
                CloudError::Refused(_) if control.is_some() => {
                    CloudError::NotOffered(operation.to_owned())
                }
                other => other,
            })?;
        let body = device_ops_body(
            &key,
            &status,
            &challenge,
            field,
            value,
            device_trust,
            self.clock.now(),
        )?;
        let client = match control {
            Some(client) => client,
            None => resolved_client(&endpoint).await?,
        };
        let url = endpoint.join(&format!("v1/nodes/{node_id}/device-operations/{path}"))?;
        let answer = if expect_content {
            post_json(&self.clock, &client, url, &body).await?
        } else {
            post_no_content(&self.clock, &client, url, &body).await?;
            Value::Null
        };
        self.mark_contact();
        Ok(answer)
    }

    /// The operations the cloud keeps for the list `list`; `device_trust`
    /// is the list's signed statement as it is now (see the module
    /// documentation), left out when there is none.
    pub async fn pull_device_operations(
        &self,
        list: &ListId,
        device_trust: Option<Value>,
    ) -> Result<PulledOps> {
        let answer = self
            .device_ops_request(
                DEVICE_OPS_PULL_OPERATION,
                "pull",
                "list",
                queue::list_json(list),
                device_trust,
                true,
            )
            .await?;
        PulledOps::from_json(&answer)
            .map_err(|_| CloudError::Network("invalid device operations".into()))
    }

    /// Send the answers to pulled operations (1 to 32), with the list's
    /// signed statement as it is after they were applied.
    pub async fn report_device_operations(
        &self,
        results: &[OpResult],
        device_trust: Option<Value>,
    ) -> Result<()> {
        let results = queue::results_json(results)
            .ok_or_else(|| CloudError::Invalid("invalid device operation results".into()))?;
        self.device_ops_request(
            DEVICE_OPS_RESULT_OPERATION,
            "results",
            "results",
            results,
            device_trust,
            false,
        )
        .await
        .map(|_| ())
    }

    /// One pass: pull, apply, answer, and pull again while a full batch
    /// came (at most [`MAX_PULLS_PER_PASS`] pulls).
    pub async fn sync_device_operations(&self) -> Result<DeviceOpsPass> {
        let mut pass = DeviceOpsPass::default();
        for _ in 0..MAX_PULLS_PER_PASS {
            // The list and its statement together: the head the pull
            // carries is the one the batch is applied on.
            let list = self.with_devices(|devices, link, now, at| {
                match devices.queue_list(link, now, at) {
                    Some(list) => Ok((list, devices.proof(link, now, at))),
                    None => Err(devices.problem().unwrap_or(super::devices::UNAVAILABLE)),
                }
            })?;
            let (list, device_trust) = match list {
                Ok(list) => list,
                Err(problem) => {
                    pass.skipped = Some(problem);
                    pass.more = false;
                    return Ok(pass);
                }
            };
            let pulled = self.pull_device_operations(&list, device_trust).await?;
            pass.pulls += 1;
            pass.received += pulled.len();
            pass.more = false;
            if pulled.is_empty() {
                break;
            }
            // Applied and stated together: the answers carry the head
            // right after the batch.
            let (outcome, device_trust) = self.with_devices(|devices, link, now, at| {
                let outcome = devices.apply_queued(link, &list, &pulled, now, at);
                (outcome, devices.proof(link, now, at))
            })?;
            pass.changed |= outcome.changed;
            pass.held += outcome.held;
            for chunk in outcome.results.chunks(queue::MAX_RESULTS) {
                self.report_device_operations(chunk, device_trust.clone())
                    .await?;
                pass.reported += chunk.len();
            }
            // More may wait after a full batch, also when the relay's were
            // held behind full signed ones (the next pull brings the rest
            // of the signed ones first); not after a batch stopped by a
            // failure, which would only come back the same.
            pass.more = pulled.is_full() && !outcome.stopped;
            if !pass.more {
                break;
            }
        }
        Ok(pass)
    }
}

/// The loop that runs passes (see the module documentation).
pub(crate) async fn run_loop(
    node: CloudNode,
    mut stop: tokio::sync::watch::Receiver<bool>,
    pacing: Pacing,
) {
    let signals = Arc::clone(&node.signals);
    let mut unsupported_logged = false;
    loop {
        let started = tokio::time::Instant::now();
        let mut pause = pacing.fallback;
        let mut wake = true;
        if node.status().phase == LinkPhase::Linked {
            let pass = tokio::time::timeout(pacing.budget, node.sync_device_operations());
            let passed = tokio::select! {
                passed = pass => passed,
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break; }
                    continue;
                }
            };
            match passed {
                Ok(Ok(pass)) => {
                    unsupported_logged = false;
                    if pass.received > 0 {
                        tracing::info!(
                            received = pass.received,
                            answered = pass.reported,
                            left = pass.held,
                            changed = pass.changed,
                            "Device list changes kept by the cloud were taken"
                        );
                    }
                    // Operations left for later come back once their
                    // delivery lease ends; only a full batch is pulled
                    // again soon.
                    if pass.more {
                        pause = pacing.min_gap;
                    }
                }
                Ok(Err(error)) if is_unsupported(&error) => {
                    if !unsupported_logged {
                        tracing::info!(
                            "This cloud does not keep device list changes for this recorder"
                        );
                        unsupported_logged = true;
                    }
                    pause = pacing.unsupported_retry;
                    wake = false;
                }
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "Taking device list changes from the cloud failed")
                }
                Err(_) => tracing::warn!("Taking device list changes from the cloud timed out"),
            }
        }
        let earliest = started + pacing.min_gap;
        let deadline = (tokio::time::Instant::now() + pause).max(earliest);
        if !rest(
            earliest,
            deadline,
            wake.then_some(&signals.device_ops),
            &mut stop,
        )
        .await
        {
            break;
        }
    }
}
