//! Clip export for the web portal.
//!
//! A recorder manager asks the portal for a clip; the portal queues a job and
//! wakes this node (`export_pull` event). The node takes the job with a
//! signed `export_pull`, cuts the clip with the same engine as the desktop
//! (`crate::export`: the video is copied, never re-encoded, unless the
//! camera's exports carry a visible watermark, which then names
//! [`crate::export::watermark::PORTAL_USER`] as who exported), and reports with
//! signed `export_report`s every [`REPORT_INTERVAL`]:
//!
//! 1. `running` with its progress;
//! 2. `ready` with the file's size — the reply carries a presigned PUT URL
//!    for exactly that many bytes (object storage; the node holds no
//!    storage credentials and the portal never relays the video);
//! 3. `uploading` with the upload's progress, then `uploaded`;
//! 4. or `failed` / `cancelled`. Any reply may say `cancel`: the node stops.
//!
//! The clip file is removed from this computer once uploaded (or abandoned).
//! An upload URL must be HTTPS on a public host, resolved to public addresses
//! and pinned like every cloud connection; plain HTTP on 127.0.0.1 only under
//! the development policy ([`super::EndpointPolicy`]).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use time::{Duration as TimeDuration, OffsetDateTime};

use super::{
    fmt_time, sign_value, validate_host, validate_resolved_ips, without_signature, CloudError,
    CloudNode, CloudStatus, LinkPhase, Result, NODE_AUDIENCE,
};
use crate::cloud::permits::{Permit, Permits, EXPORT_WAIT, NOT_ALLOWED_BY_DEVICE};
use crate::export::{ExportRequest, ExportService, ExportStatus, TimelapseOptions};
use crate::playback::session::PlaybackSegment;
use nw_core::json::ValueExt;

pub const EXPORT_PULL_OPERATION: &str = "export_pull";
pub const EXPORT_REPORT_OPERATION: &str = "export_report";
/// Longest the cloud holds an export pull open; below the cloud client's
/// 20 s request timeout.
pub const EXPORT_PULL_WAIT: Duration = Duration::from_secs(15);
/// A pull that came back at once is not repeated sooner than this.
const EXPORT_PULL_MIN_CYCLE: Duration = Duration::from_secs(2);
/// How often a running job reports (the portal fails one silent for 3 min).
pub const REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// Clips cut for the portal at once (the portal hands out no more).
const MAX_RUNNING: usize = 3;
const MAX_ERROR_CHARS: usize = 300;
/// Terminal reports are retried this often before the job is let go.
const FINAL_REPORT_ATTEMPTS: u32 = 5;

/// A job the portal queued for this node.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ExportJob {
    pub export_id: String,
    pub camera_id: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub max_bytes: u64,
    /// A timelapse (keyframes sampled at an interval) instead of a clip.
    #[serde(default)]
    pub timelapse: Option<TimelapseOptions>,
}

/// What the export pull tells the portal this node can cut besides plain
/// clips (in the pull's `known` option, which portals without timelapse
/// accept and ignore): a portal hands out timelapse jobs only to nodes that
/// say so, so an older node never turns one into a month-long clip.
pub const EXPORT_FORMATS: &str = "timelapse";

/// What a job reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportProgress {
    /// `running`, `ready`, `uploading`, `uploaded`, `failed` or `cancelled`.
    pub state: &'static str,
    /// 0–1, rounded to thousandths (the signature covers its JSON text).
    pub progress: f64,
    pub size_bytes: Option<u64>,
    pub duration_ms: Option<i64>,
    pub first_ms: Option<i64>,
    pub audio: Option<bool>,
    pub error: Option<String>,
}

/// The portal's answer to a report.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct ExportReply {
    #[serde(default)]
    pub cancel: bool,
    #[serde(default)]
    pub upload_url: Option<String>,
}

/// What the node needs to cut clips: the export engine, and the camera's
/// recordings overlapping a range.
pub type SegmentLookup = Arc<
    dyn Fn(
            String,
            i64,
            i64,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<Vec<PlaybackSegment>, String>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

/// The watermark a portal export of a camera carries, if any
/// ([`crate::export::watermark::for_camera`]).
pub type WatermarkLookup = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Option<crate::export::watermark::Watermark>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

#[derive(Clone)]
pub struct ExportSource {
    pub service: Arc<ExportService>,
    pub segments: SegmentLookup,
    /// Where each finished job is recorded (`crate::audit`); None in tests.
    pub audit: Option<Arc<crate::audit::AuditLog>>,
    pub watermark: WatermarkLookup,
    /// What paired devices allowed; `None` (tests) asks for no permission.
    pub permits: Option<Arc<Permits>>,
}

fn valid_job(job: &ExportJob) -> bool {
    job.export_id.len() == 32
        && job
            .export_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !job.camera_id.is_empty()
        && job.camera_id.len() <= 64
        && job
            .camera_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && job.end_ms > job.start_ms
        && job.max_bytes > 0
        && job
            .timelapse
            .is_none_or(|options| options.validate(job.start_ms, job.end_ms).is_ok())
}

/// The signed `export-reports` body. Every field is present (null when
/// unknown) so the signature covers exactly what the cloud's model renders.
pub(super) fn export_report_body(
    key: &ed25519_dalek::SigningKey,
    status: &CloudStatus,
    challenge: &str,
    export_id: &str,
    report: &ExportProgress,
    issued: OffsetDateTime,
) -> Result<Value> {
    let first_at = report
        .first_ms
        .map(|ms| {
            OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
                .map_err(|e| CloudError::Invalid(e.to_string()))
                .and_then(fmt_time)
        })
        .transpose()?;
    let progress = (report.progress.clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    let error = report.error.as_ref().map(|text| -> String {
        text.chars()
            .filter(|c| !c.is_control())
            .take(MAX_ERROR_CHARS)
            .collect()
    });
    let mut body = json!({
        "protocol_version":1,"tenant_id":status.tenant_id,"node_id":status.node_id,
        "audience":NODE_AUDIENCE,"auth_epoch":status.auth_epoch,
        "issued_at":fmt_time(issued)?,"expires_at":fmt_time(issued+TimeDuration::seconds(60))?,
        "challenge":challenge,"export_id":export_id,"state":report.state,"progress":progress,
        "size_bytes":report.size_bytes,"duration_ms":report.duration_ms,"first_at":first_at,
        "audio":report.audio,"error":error,"signature":""
    });
    body.set(
        "signature",
        Value::String(sign_value(key, &without_signature(&body))?),
    );
    Ok(body)
}

impl CloudNode {
    /// Export jobs waiting for this node, held open by the cloud for up to
    /// `wait` until one arrives. Taking a job starts it on the cloud's side.
    pub async fn pull_exports(&self, wait: Duration) -> Result<Vec<ExportJob>> {
        let outcome = self.request_exports(wait).await;
        self.note(&outcome);
        outcome
    }

    async fn request_exports(&self, wait: Duration) -> Result<Vec<ExportJob>> {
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
            .node_challenge(&client, &endpoint, &key, &status, EXPORT_PULL_OPERATION)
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
        let mut url = endpoint.join(&format!("v1/nodes/{node_id}/export-pulls"))?;
        url.query_pairs_mut()
            .append_pair("wait", &wait.as_secs().to_string())
            .append_pair("known", EXPORT_FORMATS);
        let response = self
            .control_post_json(&endpoint, &client, url, &proof)
            .await?;
        self.mark_contact();
        let jobs: Vec<ExportJob> = serde_json::from_value(response.at("exports").clone())
            .map_err(|_| CloudError::Network("invalid export jobs".into()))?;
        if jobs.len() > MAX_RUNNING || !jobs.iter().all(valid_job) {
            return Err(CloudError::Network("invalid export jobs".into()));
        }
        Ok(jobs)
    }

    /// Report on one job; the reply says whether to stop and, for `ready`,
    /// where to upload.
    pub async fn report_export(
        &self,
        export_id: &str,
        report: &ExportProgress,
    ) -> Result<ExportReply> {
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
            .node_challenge(&client, &endpoint, &key, &status, EXPORT_REPORT_OPERATION)
            .await?;
        let node_id = status.node_id.clone().ok_or(CloudError::State)?;
        let body = export_report_body(
            &key,
            &status,
            &challenge,
            export_id,
            report,
            self.clock.now(),
        )?;
        let url = endpoint.join(&format!("v1/nodes/{node_id}/export-reports"))?;
        let response = self
            .control_post_json(&endpoint, &client, url, &body)
            .await?;
        self.mark_contact();
        serde_json::from_value(response)
            .map_err(|_| CloudError::Network("invalid export reply".into()))
    }

    fn allows_loopback_http(&self) -> bool {
        self.lock()
            .map(|inner| inner.policy.allow_loopback_http)
            .unwrap_or(false)
    }
}

/// Check an upload URL and build a client pinned to its (public) addresses.
/// No overall timeout: a clip of gigabytes takes as long as the uplink needs.
pub(crate) async fn upload_client(
    raw: &str,
    allow_loopback_http: bool,
) -> Result<(reqwest::Url, reqwest::Client)> {
    let url =
        reqwest::Url::parse(raw).map_err(|_| CloudError::Invalid("invalid upload URL".into()))?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(CloudError::Invalid("invalid upload URL".into()));
    }
    let host = url
        .host_str()
        .ok_or_else(|| CloudError::Invalid("invalid upload URL".into()))?
        .to_owned();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| CloudError::Invalid("invalid upload URL".into()))?;
    let addresses: Vec<SocketAddr> = match url.scheme() {
        "http" if allow_loopback_http && host == "127.0.0.1" => {
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)]
        }
        "https" => {
            validate_host(&url)?;
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|e| CloudError::Network(format!("upload DNS resolution failed: {e}")))?
                .collect();
            validate_resolved_ips(&resolved.iter().map(SocketAddr::ip).collect::<Vec<_>>())?;
            resolved
        }
        _ => {
            return Err(CloudError::Invalid(
                "the upload URL must be HTTPS on a public host".into(),
            ))
        }
    };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .resolve_to_addrs(&host, &addresses)
        .build()
        .map_err(|e| CloudError::Network(e.to_string()))?;
    Ok((url, client))
}

/// PUT `path` (exactly `size` bytes) to the presigned `url`, counting the
/// bytes sent into `sent`.
pub(crate) async fn upload_file(
    client: &reqwest::Client,
    url: reqwest::Url,
    path: &Path,
    size: u64,
    sent: Arc<AtomicU64>,
) -> Result<()> {
    use futures_util::StreamExt as _;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| CloudError::Store(format!("the clip could not be read: {e}")))?;
    let stream = tokio_util::io::ReaderStream::new(file).inspect(move |chunk| {
        if let Ok(bytes) = chunk {
            sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
    });
    let response = client
        .put(url)
        // The URL's signature covers the length: exactly the reported size.
        .header(reqwest::header::CONTENT_LENGTH, size)
        .header(reqwest::header::CONTENT_TYPE, "video/mp4")
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await
        .map_err(|e| CloudError::Network(format!("upload failed: {}", e.without_url())))?;
    if !response.status().is_success() {
        return Err(CloudError::Network(format!(
            "upload refused: HTTP {}",
            response.status().as_u16()
        )));
    }
    Ok(())
}

/// Jobs this node is working on, so a job taken twice runs once.
#[derive(Default, Clone)]
pub(crate) struct RunningExports(Arc<Mutex<HashSet<String>>>);

impl RunningExports {
    pub(crate) fn len(&self) -> usize {
        self.0.lock().map(|set| set.len()).unwrap_or(0)
    }

    fn claim(&self, export_id: &str) -> bool {
        self.0
            .lock()
            .map(|mut set| set.insert(export_id.to_owned()))
            .unwrap_or(false)
    }

    fn release(&self, export_id: &str) {
        if let Ok(mut set) = self.0.lock() {
            set.remove(export_id);
        }
    }
}

/// Start `job` unless it already runs (or too many do).
pub(crate) fn start_job(
    node: CloudNode,
    source: ExportSource,
    running: RunningExports,
    job: ExportJob,
) {
    if running.len() >= MAX_RUNNING || !running.claim(&job.export_id) {
        return;
    }
    tokio::spawn(async move {
        let export_id = job.export_id.clone();
        run_job(&node, &source, job).await;
        running.release(&export_id);
    });
}

async fn report(
    node: &CloudNode,
    export_id: &str,
    progress: &ExportProgress,
) -> Option<ExportReply> {
    match node.report_export(export_id, progress).await {
        Ok(reply) => Some(reply),
        Err(error) => {
            tracing::warn!(export_id = %export_id, %error, "Export report not delivered");
            None
        }
    }
}

/// A final report: retried, since the portal otherwise waits minutes to
/// learn the job ended.
async fn report_final(node: &CloudNode, export_id: &str, progress: ExportProgress) {
    for _ in 0..FINAL_REPORT_ATTEMPTS {
        if report(node, export_id, &progress).await.is_some() {
            return;
        }
        tokio::time::sleep(REPORT_INTERVAL).await;
    }
}

fn failed(error: impl Into<String>) -> ExportProgress {
    ExportProgress {
        state: "failed",
        error: Some(error.into()),
        ..ExportProgress::default()
    }
}

fn cancelled() -> ExportProgress {
    ExportProgress {
        state: "cancelled",
        ..ExportProgress::default()
    }
}

/// How a portal export ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Delivered,
    Failed(String),
    Cancelled,
}

/// Run a portal export, then record how it ended in the audit log.
async fn run_job(node: &CloudNode, source: &ExportSource, job: ExportJob) {
    let (camera_id, start_ms, end_ms) = (job.camera_id.clone(), job.start_ms, job.end_ms);
    let (export_id, timelapse) = (job.export_id.clone(), job.timelapse.is_some());
    let watermark = (source.watermark)(job.camera_id.clone()).await;
    let watermarked = watermark.is_some();
    let outcome = run_job_steps(node, source, job, watermark).await;
    let Some(audit) = &source.audit else {
        return;
    };
    let mut details = json!({
        "camera_id": camera_id,
        "start_ms": start_ms,
        "end_ms": end_ms,
        "timelapse": timelapse,
        "export_id": export_id,
    });
    if watermarked {
        details.set("watermarked", json!(true));
    }
    match &outcome {
        Outcome::Delivered => {}
        Outcome::Failed(error) => {
            details.set("error", json!(crate::audit::redact::scrub_text(error)));
        }
        Outcome::Cancelled => {
            details.set("cancelled", json!(true));
        }
    }
    audit.record(crate::audit::NewEntry::new(
        &crate::audit::Caller::portal(),
        crate::audit::Action::RecordingExported,
        camera_id,
        details,
        outcome == Outcome::Delivered,
    ));
}

/// How a local export that [`follow_local_job`] gave up on ended.
fn local_outcome(service: &ExportService, local_id: &str) -> Outcome {
    match service.status(local_id) {
        Some(status) if status.state == "cancelled" => Outcome::Cancelled,
        Some(status) => {
            Outcome::Failed(status.error.unwrap_or_else(|| "The export failed.".into()))
        }
        None => Outcome::Failed("The export was lost.".into()),
    }
}

async fn run_job_steps(
    node: &CloudNode,
    source: &ExportSource,
    job: ExportJob,
    watermark: Option<crate::export::watermark::Watermark>,
) -> Outcome {
    let export_id = job.export_id.clone();
    if let Some(permits) = &source.permits {
        // The cloud's order alone cuts nothing: a paired device must have
        // asked for this very clip.
        let wanted = Permit::Export {
            export_id: export_id.clone(),
            camera_id: job.camera_id.clone(),
            start_ms: job.start_ms,
            end_ms: job.end_ms,
            timelapse: job.timelapse,
        };
        if !permits.wait_for(&wanted, EXPORT_WAIT).await {
            report_final(node, &export_id, failed(NOT_ALLOWED_BY_DEVICE)).await;
            return Outcome::Failed(NOT_ALLOWED_BY_DEVICE.into());
        }
    }
    tracing::info!(export_id = %export_id, camera_id = %job.camera_id, "Web portal export started");
    let segments = match (source.segments)(job.camera_id.clone(), job.start_ms, job.end_ms).await {
        Ok(segments) => segments,
        Err(error) => {
            report_final(node, &export_id, failed(error.clone())).await;
            return Outcome::Failed(error);
        }
    };
    let request = ExportRequest {
        camera_id: job.camera_id.clone(),
        camera_name: job.camera_id.clone(),
        start_ms: job.start_ms,
        end_ms: job.end_ms,
        output: None,
        overwrite: false,
        // The portal takes the MP4 alone; a manifest would stay behind.
        sign_as: None,
        watermark,
    };
    let service = Arc::clone(&source.service);
    let timelapse = job.timelapse;
    let started = match tokio::task::spawn_blocking(move || match timelapse {
        Some(options) => service.start_timelapse(&request, segments, options),
        None => service.start(&request, segments),
    })
    .await
    {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            report_final(node, &export_id, failed(error.to_string())).await;
            return Outcome::Failed(error.to_string());
        }
        Err(_) => {
            let error = "The export could not start.";
            report_final(node, &export_id, failed(error)).await;
            return Outcome::Failed(error.into());
        }
    };
    let local_id = started.job_id.clone();
    let done = match follow_local_job(node, source, &export_id, &local_id).await {
        Some(done) => done,
        None => return local_outcome(&source.service, &local_id),
    };
    let path = PathBuf::from(&done.path);
    let outcome = deliver(node, &export_id, &job, &done, &path).await;
    let _ = tokio::fs::remove_file(&path).await;
    if let Some(sidecar) = done.analytics_path {
        let _ = tokio::fs::remove_file(sidecar).await;
    }
    outcome
}

/// Report the local job's progress until it ends; `Some` with its status
/// when the clip is written, `None` when it failed or was cancelled (already
/// reported).
async fn follow_local_job(
    node: &CloudNode,
    source: &ExportSource,
    export_id: &str,
    local_id: &str,
) -> Option<ExportStatus> {
    let mut cancelling = false;
    loop {
        tokio::time::sleep(REPORT_INTERVAL).await;
        let Some(status) = source.service.status(local_id) else {
            report_final(node, export_id, failed("The export was lost.")).await;
            return None;
        };
        match status.state {
            "done" => return Some(status),
            "failed" => {
                let error = status.error.unwrap_or_else(|| "The export failed.".into());
                report_final(node, export_id, failed(error)).await;
                return None;
            }
            "cancelled" => {
                report_final(node, export_id, cancelled()).await;
                return None;
            }
            _ if cancelling => {}
            _ => {
                let progress = ExportProgress {
                    state: "running",
                    progress: status.progress,
                    ..ExportProgress::default()
                };
                if report(node, export_id, &progress)
                    .await
                    .is_some_and(|reply| reply.cancel)
                {
                    tracing::info!(export_id = %export_id, "Web portal export cancelled");
                    source.service.cancel(local_id);
                    cancelling = true;
                }
            }
        }
    }
}

/// Hand a finished clip to object storage.
async fn deliver(
    node: &CloudNode,
    export_id: &str,
    job: &ExportJob,
    done: &ExportStatus,
    path: &Path,
) -> Outcome {
    let size = done.size_bytes.unwrap_or(0);
    if size == 0 {
        let error = "The clip is empty.";
        report_final(node, export_id, failed(error)).await;
        return Outcome::Failed(error.into());
    }
    if size > job.max_bytes {
        let error = format!(
            "The clip is larger than {} MB; export a shorter one.",
            job.max_bytes / 1_000_000
        );
        report_final(node, export_id, failed(error.clone())).await;
        return Outcome::Failed(error);
    }
    let ready = ExportProgress {
        state: "ready",
        progress: 1.0,
        size_bytes: Some(size),
        duration_ms: done.duration_ms,
        first_ms: done.first_ms,
        audio: done.audio,
        error: None,
    };
    let reply = report(node, export_id, &ready).await;
    let Some(url) = reply.as_ref().and_then(|reply| reply.upload_url.clone()) else {
        if reply.is_some_and(|reply| reply.cancel) {
            return Outcome::Cancelled;
        }
        let error = "No upload address was given.";
        report_final(node, export_id, failed(error)).await;
        return Outcome::Failed(error.into());
    };
    let (url, client) = match upload_client(&url, node.allows_loopback_http()).await {
        Ok(checked) => checked,
        Err(error) => {
            report_final(node, export_id, failed(error.to_string())).await;
            return Outcome::Failed(error.to_string());
        }
    };
    let sent = Arc::new(AtomicU64::new(0));
    let upload = upload_file(&client, url, path, size, Arc::clone(&sent));
    tokio::pin!(upload);
    let outcome = loop {
        tokio::select! {
            outcome = &mut upload => break outcome,
            _ = tokio::time::sleep(REPORT_INTERVAL) => {
                let progress = ExportProgress {
                    state: "uploading",
                    progress: sent.load(Ordering::Relaxed) as f64 / size as f64,
                    ..ExportProgress::default()
                };
                if report(node, export_id, &progress).await.is_some_and(|reply| reply.cancel) {
                    tracing::info!(export_id = %export_id, "Web portal export cancelled while uploading");
                    report_final(node, export_id, cancelled()).await;
                    return Outcome::Cancelled;
                }
            }
        }
    };
    match outcome {
        Ok(()) => {
            tracing::info!(export_id = %export_id, size, "Web portal export uploaded");
            report_final(
                node,
                export_id,
                ExportProgress {
                    state: "uploaded",
                    progress: 1.0,
                    ..ExportProgress::default()
                },
            )
            .await;
            Outcome::Delivered
        }
        Err(error) => {
            tracing::warn!(export_id = %export_id, %error, "Web portal export upload failed");
            report_final(node, export_id, failed(error.to_string())).await;
            Outcome::Failed(error.to_string())
        }
    }
}

/// The scheduler's export loop: pull jobs (long-polling, or on an event when
/// the portal sends them) and start each.
pub(crate) async fn run_loop(
    node: CloudNode,
    source: ExportSource,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let running = RunningExports::default();
    let signals = Arc::clone(&node.signals);
    let mut unsupported_logged = false;
    loop {
        let started = tokio::time::Instant::now();
        let mut pause = EXPORT_PULL_MIN_CYCLE;
        let pushed = node.events_pushed();
        let mut wake = pushed;
        if node.status().phase == LinkPhase::Linked {
            let wait = if pushed {
                Duration::ZERO
            } else {
                EXPORT_PULL_WAIT
            };
            let pull = tokio::time::timeout(wait + Duration::from_secs(5), node.pull_exports(wait));
            let pulled = tokio::select! {
                pulled = pull => pulled,
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() { break; }
                    continue;
                }
            };
            match pulled {
                Ok(Ok(jobs)) => {
                    unsupported_logged = false;
                    for job in jobs {
                        start_job(node.shared(), source.clone(), running.clone(), job);
                    }
                }
                Ok(Err(CloudError::Network(message))) if message == "HTTP 404 Not Found" => {
                    if !unsupported_logged {
                        tracing::info!("This cloud does not offer clip export");
                        unsupported_logged = true;
                    }
                    pause = Duration::from_secs(300);
                    wake = false;
                }
                Ok(Err(error)) => tracing::warn!(error = %error, "Cloud export poll failed"),
                Err(_) => tracing::warn!("Cloud export poll timed out"),
            }
        }
        let earliest = started + pause;
        let deadline = if wake {
            tokio::time::Instant::now() + super::EVENT_FALLBACK
        } else {
            earliest
        };
        if !super::rest(
            earliest,
            deadline,
            wake.then_some(&signals.exports),
            &mut stop,
        )
        .await
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upload_urls_must_be_public_https_or_development_loopback() {
        for raw in [
            "http://objects.example.com/x?sig=1",
            "https://user:pw@objects.example.com/x",
            "https://10.0.0.8/x",
            "https://localhost/x",
            "ftp://objects.example.com/x",
            "not a url",
        ] {
            assert!(upload_client(raw, true).await.is_err(), "{raw}");
        }
        assert!(
            upload_client("http://127.0.0.1:9000/b/k?X-Amz-Signature=1", false)
                .await
                .is_err()
        );
        let (url, _) = upload_client("http://127.0.0.1:9000/b/k?X-Amz-Signature=1", true)
            .await
            .unwrap();
        assert_eq!(
            url.query(),
            Some("X-Amz-Signature=1"),
            "the signature is kept"
        );
    }

    #[test]
    fn jobs_are_checked_before_anything_runs() {
        let job = ExportJob {
            export_id: "0123456789abcdef0123456789abcdef".into(),
            camera_id: "cam-1".into(),
            start_ms: 1_000,
            end_ms: 2_000,
            max_bytes: 10,
            timelapse: None,
        };
        assert!(valid_job(&job));
        let timelapse = ExportJob {
            end_ms: 3_600_000,
            timelapse: Some(TimelapseOptions {
                interval_sec: 10,
                fps: 30,
            }),
            ..job.clone()
        };
        assert!(valid_job(&timelapse));
        let parsed: ExportJob = serde_json::from_value(serde_json::json!({
            "export_id": job.export_id, "camera_id": "cam-1", "start_ms": 1_000,
            "end_ms": 3_600_000, "max_bytes": 10, "timelapse": {"interval_sec": 10, "fps": 30}
        }))
        .unwrap();
        assert_eq!(parsed, timelapse);
        for bad in [
            ExportJob {
                export_id: "ABC".into(),
                ..job.clone()
            },
            ExportJob {
                camera_id: "../x".into(),
                ..job.clone()
            },
            ExportJob {
                end_ms: 1_000,
                ..job.clone()
            },
            ExportJob {
                max_bytes: 0,
                ..job.clone()
            },
            ExportJob {
                timelapse: Some(TimelapseOptions {
                    interval_sec: 0,
                    fps: 30,
                }),
                ..timelapse.clone()
            },
            ExportJob {
                end_ms: 40 * 24 * 3_600_000,
                ..timelapse.clone()
            },
        ] {
            assert!(!valid_job(&bad), "{bad:?}");
        }
    }

    /// A one-request HTTP server: what the upload sent (head, body).
    async fn receive_one(listener: tokio::net::TcpListener) -> (String, Vec<u8>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut buffer = [0u8; 65_536];
        let (head, length) = loop {
            let n = socket.read(&mut buffer).await.unwrap();
            received.extend_from_slice(&buffer[..n]);
            if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&received[..end]).to_string();
                let length: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .expect("content-length sent");
                received.drain(..end + 4);
                break (head, length);
            }
        };
        while received.len() < length {
            let n = socket.read(&mut buffer).await.unwrap();
            received.extend_from_slice(&buffer[..n]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
        (head, received)
    }

    #[tokio::test]
    async fn a_clip_is_put_whole_with_its_exact_length() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(receive_one(listener));
        let path =
            std::env::temp_dir().join(format!("nw-upload-{}.mp4", uuid::Uuid::new_v4().simple()));
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();
        let (url, client) = upload_client(
            &format!("http://127.0.0.1:{port}/exports/t/e.mp4?X-Amz-Signature=abc"),
            true,
        )
        .await
        .unwrap();
        let sent = Arc::new(AtomicU64::new(0));
        upload_file(&client, url, &path, content.len() as u64, Arc::clone(&sent))
            .await
            .unwrap();
        let (head, body) = server.await.unwrap();
        assert!(
            head.starts_with("PUT /exports/t/e.mp4?X-Amz-Signature=abc HTTP/1.1"),
            "{head}"
        );
        assert!(
            !head.to_ascii_lowercase().contains("transfer-encoding"),
            "not chunked: {head}"
        );
        assert!(head
            .to_ascii_lowercase()
            .contains("content-type: video/mp4"));
        assert_eq!(body, content);
        assert_eq!(sent.load(Ordering::Relaxed), content.len() as u64);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn a_refused_upload_is_an_error() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
        });
        let path =
            std::env::temp_dir().join(format!("nw-upload-{}.mp4", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, b"clip").unwrap();
        let (url, client) = upload_client(&format!("http://127.0.0.1:{port}/k"), true)
            .await
            .unwrap();
        let error = upload_file(&client, url, &path, 4, Arc::new(AtomicU64::new(0)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("403"), "{error}");
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod export_report_contract {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use ed25519_dalek::SigningKey;

    const FIXTURE: &str = "src/cloud/fixtures/export-report-v1.json";

    /// Deterministic signed reports. The web portal verifies this exact
    /// fixture (`tests/test_export_contract_fixture.py`), so both sides agree
    /// on the signed bytes: a running report, a ready one with every field,
    /// and a failure with non-ASCII text.
    fn signed_bodies() -> Value {
        let key = SigningKey::from_bytes(&[11u8; 32]);
        let status = CloudStatus {
            phase: LinkPhase::Linked,
            endpoint: None,
            tenant_id: Some("6ba7b811-9dad-11d1-80b4-00c04fd430c8".into()),
            node_id: Some("6ba7b810-9dad-11d1-80b4-00c04fd430c8".into()),
            auth_epoch: Some(3),
            last_check_in: None,
        };
        let issued = OffsetDateTime::from_unix_timestamp(1_790_000_000).expect("valid time");
        let id = "0123456789abcdef0123456789abcdef";
        let sign = |challenge: &str, report: ExportProgress| {
            export_report_body(&key, &status, challenge, id, &report, issued)
                .expect("signed report")
        };
        json!({
            "public_key": URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
            "running": sign("challenge-1", ExportProgress { state: "running", progress: 0.4567, ..ExportProgress::default() }),
            "ready": sign("challenge-2", ExportProgress {
                state: "ready", progress: 1.0, size_bytes: Some(5_368_709_120), duration_ms: Some(600_400),
                first_ms: Some(1_789_808_998_500), audio: Some(true), error: None }),
            "failed": sign("challenge-3", ExportProgress {
                state: "failed", error: Some("Les enregistrements sont « image/jpeg »\n".into()),
                ..ExportProgress::default() }),
        })
    }

    #[test]
    fn signed_export_reports_match_the_shared_fixture() {
        let bodies = signed_bodies();
        assert_eq!(
            bodies["running"]["progress"],
            json!(0.457),
            "rounded to thousandths"
        );
        assert_eq!(
            bodies["ready"]["first_at"],
            json!("2026-09-19T09:09:58Z"),
            "whole seconds"
        );
        assert_eq!(
            bodies["failed"]["error"],
            json!("Les enregistrements sont « image/jpeg »"),
            "no control characters"
        );
        let fixture: Value = serde_json::from_str(include_str!("fixtures/export-report-v1.json"))
            .expect("fixture is JSON");
        assert_eq!(
            bodies, fixture,
            "regenerate with: cargo test -- --ignored write_export_report_fixture"
        );
    }

    #[test]
    #[ignore = "writes the shared fixture"]
    fn write_export_report_fixture() {
        let text = serde_json::to_string_pretty(&signed_bodies()).expect("serialize") + "\n";
        std::fs::write(FIXTURE, text).expect("write fixture");
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Default)]
    struct Fake {
        reports: Vec<Value>,
        report_replies: VecDeque<Value>,
        pulls: usize,
        /// Status the export pull answers with (0: 200).
        pull_status: u16,
        jobs: Vec<Value>,
    }
    type Shared = Arc<Mutex<Fake>>;

    /// Read one HTTP request: its request line and JSON body.
    async fn read_request(socket: &mut TcpStream) -> Option<(String, Value)> {
        let mut received = Vec::new();
        let mut buffer = [0u8; 8192];
        let end = loop {
            let n = socket.read(&mut buffer).await.ok()?;
            if n == 0 {
                return None;
            }
            received.extend_from_slice(&buffer[..n]);
            if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
        };
        let head = String::from_utf8_lossy(&received[..end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0);
        while received.len() < end + length {
            let n = socket.read(&mut buffer).await.ok()?;
            if n == 0 {
                return None;
            }
            received.extend_from_slice(&buffer[..n]);
        }
        let line = head.lines().next()?.to_owned();
        let body = serde_json::from_slice(&received[end..end + length]).unwrap_or(Value::Null);
        Some((line, body))
    }

    async fn respond(socket: &mut TcpStream, status: u16, body: &Value) {
        let reason = match status {
            200 => "OK",
            201 => "Created",
            404 => "Not Found",
            _ => "Error",
        };
        let body = serde_json::to_vec(body).unwrap();
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&body).await;
    }

    async fn serve(mut socket: TcpStream, fake: Shared) {
        let Some((line, body)) = read_request(&mut socket).await else {
            return;
        };
        if line.contains("/node-auth/challenges") {
            let operation = body["operation"].as_str().unwrap_or_default();
            let challenge = json!({
                "protocol_version": 1, "audience": NODE_AUDIENCE, "operation": operation,
                "challenge": "challenge-0000000000000001", "expires_at": "2099-01-01T00:01:00Z"
            });
            respond(&mut socket, 201, &challenge).await;
        } else if line.contains("/export-pulls") {
            let (status, jobs) = {
                let mut fake = fake.lock().unwrap();
                fake.pulls += 1;
                (fake.pull_status, std::mem::take(&mut fake.jobs))
            };
            let status = if status == 0 { 200 } else { status };
            respond(&mut socket, status, &json!({ "exports": jobs })).await;
        } else if line.contains("/export-reports") {
            let reply = {
                let mut fake = fake.lock().unwrap();
                fake.reports.push(body);
                fake.report_replies.pop_front().unwrap_or_else(|| json!({}))
            };
            respond(&mut socket, 200, &reply).await;
        } else {
            respond(&mut socket, 404, &json!({})).await;
        }
    }

    async fn fake_cloud(fake: Shared) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, Arc::clone(&fake)));
            }
        });
        format!("http://{address}/")
    }

    fn linked(endpoint: &str) -> (CloudNode, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nw-exports-run-{}", uuid::Uuid::new_v4()));
        let options = super::super::CloudOptions {
            policy: super::super::EndpointPolicy {
                allow_loopback_http: true,
                pinned: None,
            },
            ..super::super::CloudOptions::default()
        };
        let mut node = CloudNode::open_with_options(dir.clone(), options).unwrap();
        node.install_linked_for_test(
            endpoint,
            "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
            "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
            7,
        )
        .unwrap();
        (node, dir)
    }

    /// An export engine whose segment lookup says `error` or finds nothing.
    fn source(error: Option<&str>) -> ExportSource {
        let error = error.map(str::to_owned);
        ExportSource {
            service: Arc::new(ExportService::new()),
            segments: Arc::new(move |_, _, _| {
                let result = match &error {
                    Some(error) => Err(error.clone()),
                    None => Ok(Vec::new()),
                };
                Box::pin(async move { result })
            }),
            audit: None,
            watermark: Arc::new(|_| Box::pin(async { None })),
            permits: None,
        }
    }

    fn job(id: &str) -> ExportJob {
        ExportJob {
            export_id: id.into(),
            camera_id: "cam-1".into(),
            start_ms: 1_000,
            end_ms: 61_000,
            max_bytes: 10_000_000,
            timelapse: None,
        }
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition never held");
    }

    fn states(fake: &Shared) -> Vec<String> {
        fake.lock()
            .unwrap()
            .reports
            .iter()
            .map(|r| r["state"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn done_status(size: Option<u64>, path: &Path) -> ExportStatus {
        ExportStatus {
            analytics_path: None,
            analytics_error: None,
            analytics_truncated: None,
            job_id: "local".into(),
            camera_id: "cam-1".into(),
            state: "done",
            progress: 1.0,
            path: path.to_string_lossy().into_owned(),
            start_ms: 1_000,
            end_ms: 61_000,
            created_ms: 0,
            first_ms: Some(1_000),
            last_ms: Some(61_000),
            duration_ms: Some(60_000),
            size_bytes: size,
            frames: None,
            audio: Some(true),
            audio_copied: None,
            gaps: None,
            skipped_files: None,
            truncated: None,
            error: None,
            signature: None,
            watermarked: false,
        }
    }

    #[tokio::test]
    async fn a_job_whose_lookup_fails_is_reported_failed_with_the_reason() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        run_job(&node, &source(Some("database busy")), job(ID)).await;
        let fake = fake.lock().unwrap();
        assert_eq!(fake.reports.len(), 1);
        assert_eq!(fake.reports[0]["state"], "failed");
        assert_eq!(fake.reports[0]["error"], "database busy");
        assert_eq!(fake.reports[0]["export_id"], ID);
        drop(fake);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_portal_export_is_audited_as_portal_when_it_ends() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        let audit = Arc::new(crate::audit::AuditLog::new(Arc::clone(&db)));
        let mut audited = source(Some("database busy"));
        audited.audit = Some(Arc::clone(&audit));
        run_job(&node, &audited, job(ID)).await;
        audit.flush().await;
        let entries = crate::audit::store::list(
            &db.lock().unwrap(),
            &crate::audit::store::Filter {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(
            (entry.actor.as_str(), entry.source.as_str()),
            ("portal", "cloud")
        );
        assert_eq!(
            (entry.action.as_str(), entry.target.as_str(), entry.result),
            ("recording_exported", "cam-1", "failed")
        );
        let details: Value = serde_json::from_str(&entry.details).unwrap();
        assert_eq!(details["error"], "database busy");
        assert_eq!(details["export_id"], ID);
        assert_eq!(
            (details["start_ms"].as_i64(), details["end_ms"].as_i64()),
            (Some(1_000), Some(61_000))
        );
    }

    /// A portal export of a watermarked camera says so in the audit log; a
    /// camera without one leaves the entry as it was (above).
    #[tokio::test]
    async fn a_watermarked_portal_export_is_audited_as_watermarked() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let db = Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()));
        let audit = Arc::new(crate::audit::AuditLog::new(Arc::clone(&db)));
        let mut audited = source(Some("database busy"));
        audited.audit = Some(Arc::clone(&audit));
        audited.watermark = Arc::new(|camera_id| {
            Box::pin(async move {
                Some(crate::export::watermark::Watermark {
                    camera_name: camera_id,
                    site_name: "Site".into(),
                    user: crate::export::watermark::PORTAL_USER.into(),
                    made_ms: 0,
                    made: crate::export::watermark::Made::Export,
                    position: crate::export::watermark::Position::TopRight,
                    opacity: 80,
                })
            })
        });
        run_job(&node, &audited, job(ID)).await;
        audit.flush().await;
        let entries = crate::audit::store::list(
            &db.lock().unwrap(),
            &crate::audit::store::Filter {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(entries.len(), 1);
        let details: Value = serde_json::from_str(&entries[0].details).unwrap();
        assert_eq!(details["watermarked"], true);
        let plain = source(None);
        assert!((plain.watermark)("cam-1".into()).await.is_none());
    }

    #[tokio::test]
    async fn a_job_with_no_recordings_fails_for_clips_and_timelapses() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        run_job(&node, &source(None), job(ID)).await;
        let mut lapse = job(ID);
        lapse.timelapse = Some(TimelapseOptions {
            interval_sec: 10,
            fps: 30,
        });
        run_job(&node, &source(None), lapse).await;
        assert_eq!(states(&fake), ["failed", "failed"]);
        assert!(fake.lock().unwrap().reports[0]["error"].is_string());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_job_taken_twice_runs_once_and_is_released_when_it_ends() {
        let running = RunningExports::default();
        assert!(running.claim(ID));
        assert!(!running.claim(ID));
        assert_eq!(running.len(), 1);
        running.release(ID);
        assert_eq!(running.len(), 0);

        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        // Already running: nothing starts.
        assert!(running.claim(ID));
        start_job(node.shared(), source(None), running.clone(), job(ID));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fake.lock().unwrap().reports.is_empty());
        running.release(ID);
        // Free: it runs, reports, and lets go.
        start_job(node.shared(), source(None), running.clone(), job(ID));
        until(|| !states(&fake).is_empty() && running.len() == 0).await;
        // At the limit nothing more starts.
        for n in 0..MAX_RUNNING {
            assert!(running.claim(&format!("{n:032}")));
        }
        let before = states(&fake).len();
        start_job(node.shared(), source(None), running.clone(), job(ID));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(states(&fake).len(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_empty_or_oversized_clip_is_never_uploaded() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let path = dir.join("clip.mp4");
        let mut small = job(ID);
        small.max_bytes = 5_000_000;
        deliver(&node, ID, &small, &done_status(None, &path), &path).await;
        deliver(&node, ID, &small, &done_status(Some(0), &path), &path).await;
        deliver(
            &node,
            ID,
            &small,
            &done_status(Some(9_000_000), &path),
            &path,
        )
        .await;
        let reports = fake.lock().unwrap().reports.clone();
        assert_eq!(states(&fake), ["failed", "failed", "failed"]);
        assert_eq!(reports[0]["error"], "The clip is empty.");
        assert!(reports[2]["error"]
            .as_str()
            .unwrap()
            .contains("larger than 5 MB"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_ready_clip_without_a_usable_upload_address_fails_or_stops() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let path = dir.join("clip.mp4");
        let status = done_status(Some(4), &path);
        // No address given.
        deliver(&node, ID, &job(ID), &status, &path).await;
        // The portal cancelled meanwhile: nothing more is said.
        fake.lock()
            .unwrap()
            .report_replies
            .push_back(json!({"cancel": true}));
        deliver(&node, ID, &job(ID), &status, &path).await;
        // An address that is not public HTTPS.
        fake.lock()
            .unwrap()
            .report_replies
            .push_back(json!({"upload_url": "ftp://objects.example.com/x"}));
        deliver(&node, ID, &job(ID), &status, &path).await;
        let reports = fake.lock().unwrap().reports.clone();
        assert_eq!(
            states(&fake),
            ["ready", "failed", "ready", "ready", "failed"]
        );
        assert_eq!(reports[0]["size_bytes"], 4);
        assert_eq!(reports[0]["audio"], true);
        assert_eq!(reports[1]["error"], "No upload address was given.");
        assert!(reports[4]["error"].as_str().unwrap().contains("HTTPS"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An upload target answering `status` to one PUT.
    async fn upload_target(status: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut received = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                let Ok(n) = socket.read(&mut buffer).await else {
                    return;
                };
                received.extend_from_slice(&buffer[..n]);
                let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok())
                    .unwrap_or(0);
                if n == 0 || received.len() >= end + 4 + length {
                    break;
                }
            }
            let reason = if status == 200 { "OK" } else { "Forbidden" };
            let _ = socket
                .write_all(
                    format!("HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await;
        });
        format!("http://127.0.0.1:{port}/clips/e.mp4?X-Amz-Signature=1")
    }

    #[tokio::test]
    async fn a_ready_clip_is_uploaded_and_the_outcome_reported() {
        for (status, last, error) in [(200u16, "uploaded", None), (403, "failed", Some("403"))] {
            let fake = Shared::default();
            let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
            let path = dir.join("clip.mp4");
            std::fs::write(&path, b"clip").unwrap();
            let url = upload_target(status).await;
            fake.lock()
                .unwrap()
                .report_replies
                .push_back(json!({ "upload_url": url }));
            deliver(&node, ID, &job(ID), &done_status(Some(4), &path), &path).await;
            let seen = states(&fake);
            assert_eq!(seen.first().map(String::as_str), Some("ready"));
            assert_eq!(seen.last().map(String::as_str), Some(last), "{seen:?}");
            if let Some(error) = error {
                let reports = fake.lock().unwrap().reports.clone();
                let text = reports.last().unwrap()["error"].as_str().unwrap();
                assert!(text.contains(error), "{text}");
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_lost_local_export_is_reported_failed() {
        let fake = Shared::default();
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let outcome = follow_local_job(&node, &source(None), ID, "no-such-job").await;
        assert!(outcome.is_none());
        let reports = fake.lock().unwrap().reports.clone();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["state"], "failed");
        assert_eq!(reports[0]["error"], "The export was lost.");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_report_that_cannot_be_delivered_is_dropped_quietly() {
        // Nothing listens here: the pull fails and the report is not delivered.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let (node, dir) = linked(&endpoint);
        assert!(report(&node, ID, &cancelled()).await.is_none());
        assert_eq!(failed("x").state, "failed");
        assert_eq!(cancelled().state, "cancelled");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_export_loop_pulls_starts_jobs_and_stops_on_request() {
        let fake = Shared::default();
        fake.lock().unwrap().jobs = vec![json!({
            "export_id": ID, "camera_id": "cam-1", "start_ms": 1_000, "end_ms": 61_000,
            "max_bytes": 1_000_000
        })];
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_loop(node.shared(), source(None), stopped));
        // The pulled job ran (no recordings: failed) and was reported.
        until(|| states(&fake).contains(&"failed".to_owned())).await;
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop stops")
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_cloud_without_export_backs_off_and_still_stops() {
        let fake = Shared::default();
        fake.lock().unwrap().pull_status = 404;
        let (node, dir) = linked(&fake_cloud(Arc::clone(&fake)).await);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_loop(node.shared(), source(None), stopped));
        until(|| fake.lock().unwrap().pulls >= 1).await;
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop stops")
            .unwrap();
        assert_eq!(fake.lock().unwrap().pulls, 1, "backs off after a 404");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_export_report_body_clamps_progress_and_trims_errors() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[5u8; 32]);
        let status = CloudStatus {
            phase: LinkPhase::Linked,
            endpoint: None,
            tenant_id: Some("t".into()),
            node_id: Some("n".into()),
            auth_epoch: Some(1),
            last_check_in: None,
        };
        let issued = OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
        let report = ExportProgress {
            state: "failed",
            progress: 7.0,
            error: Some(format!("a\tb{}", "x".repeat(400))),
            ..ExportProgress::default()
        };
        let body = export_report_body(&key, &status, "c", ID, &report, issued).unwrap();
        assert_eq!(body["progress"], json!(1.0));
        assert_eq!(body["error"].as_str().unwrap().chars().count(), 300);
        assert!(!body["error"].as_str().unwrap().contains('\t'));
        assert_eq!(body["first_at"], Value::Null);
    }
}
