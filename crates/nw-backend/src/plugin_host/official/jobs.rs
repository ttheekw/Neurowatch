//! Official plugin actions run as jobs, one at a time per recorder: a client
//! starts one, then reads its progress until it ends. Finished jobs are kept
//! [`KEEP_FINISHED`] for clients to read the outcome.
use super::Failure;
use crate::plugin_host::provenance::OfficialPlugin;
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};
use std::time::{Duration, Instant};

/// How long a finished job can still be read.
pub(crate) const KEEP_FINISHED: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    /// Install and Update: finding the latest release and checking the
    /// signature of its checksums.
    Resolving,
    /// Install and Update: downloading the release file (`progress`).
    Downloading,
    /// Install and Update: comparing the download with its signed checksum.
    Verifying,
    /// Install and Update: installing the verified download.
    Installing,
    /// Uninstall: removing the copy NeuroWatch installed.
    Removing,
    /// Making sure the plugin runs (starting it when it does not).
    Starting,
    /// Adding it to the recorder's plugins.
    Adding,
    /// Checking the program and the key it proves.
    Checking,
    /// Waiting for the recorder's own connection to show that key, then
    /// approving it.
    Approving,
    Done,
    Failed,
    Cancelled,
}

/// How a job ended well (approved or not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub server_id: String,
    pub approved: bool,
    /// Why it was not approved, in plain words.
    pub reason: Option<String>,
}

/// What `plugins.official.job` returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct JobView {
    pub job: String,
    /// The plugin's manifest id.
    pub plugin: &'static str,
    pub action: &'static str,
    pub step: Step,
    /// Install and Update: the version being installed, once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Install and Update: how much of the release file has arrived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

/// Bytes of a download: `total` when the server said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Progress {
    pub done: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

struct Record {
    view: JobView,
    plugin: OfficialPlugin,
    cancel: Arc<AtomicBool>,
    finished_at: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Jobs {
    records: Mutex<Vec<Record>>,
    /// The latest release of each plugin, as GitHub last said (since the
    /// recorder started): the list shows it without asking again.
    latest: Mutex<Vec<(OfficialPlugin, String)>>,
}

/// The step a job of `action` starts with.
fn first_step(action: &str) -> Step {
    match action {
        "install" | "update" => Step::Resolving,
        "uninstall" => Step::Removing,
        _ => Step::Starting,
    }
}

impl Jobs {
    fn records(&self) -> MutexGuard<'_, Vec<Record>> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remember that `version` is `plugin`'s latest release.
    pub(crate) fn remember_latest(&self, plugin: OfficialPlugin, version: &str) {
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        latest.retain(|(known, _)| *known != plugin);
        latest.push((plugin, version.to_owned()));
    }

    /// `plugin`'s latest release, when GitHub was asked since the recorder
    /// started.
    pub(crate) fn known_latest(&self, plugin: OfficialPlugin) -> Option<String> {
        self.latest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(known, _)| *known == plugin)
            .map(|(_, version)| version.clone())
    }

    /// Start a job, unless one is still running (`busy`).
    pub(crate) fn begin(
        self: &Arc<Self>,
        plugin: OfficialPlugin,
        action: &'static str,
    ) -> Result<JobHandle, Failure> {
        self.begin_at(plugin, action, Instant::now())
    }

    fn begin_at(
        self: &Arc<Self>,
        plugin: OfficialPlugin,
        action: &'static str,
        now: Instant,
    ) -> Result<JobHandle, Failure> {
        let mut records = self.records();
        prune(&mut records, now);
        if let Some(running) = records.iter().find(|record| record.finished_at.is_none()) {
            return Err(Failure::new(
                super::BUSY,
                format!(
                    "NeuroWatch is already working on {}; wait for it to finish",
                    running.plugin.name()
                ),
            ));
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        records.push(Record {
            view: JobView {
                job: id.clone(),
                plugin: plugin.manifest_id(),
                action,
                step: first_step(action),
                version: None,
                progress: None,
                server_id: None,
                approved: None,
                reason: None,
                error: None,
            },
            plugin,
            cancel: Arc::clone(&cancel),
            finished_at: None,
        });
        Ok(JobHandle {
            jobs: Arc::clone(self),
            id,
            cancel,
        })
    }

    /// A job's progress, or `None` once unknown or expired.
    pub(crate) fn get(&self, id: &str) -> Option<JobView> {
        self.get_at(id, Instant::now())
    }

    fn get_at(&self, id: &str, now: Instant) -> Option<JobView> {
        let mut records = self.records();
        prune(&mut records, now);
        records
            .iter()
            .find(|record| record.view.job == id)
            .map(|record| record.view.clone())
    }

    /// The newest job for `plugin` still kept.
    pub(crate) fn latest(&self, plugin: OfficialPlugin) -> Option<JobView> {
        let mut records = self.records();
        prune(&mut records, Instant::now());
        records
            .iter()
            .rev()
            .find(|record| record.plugin == plugin)
            .map(|record| record.view.clone())
    }

    /// Ask a job to stop at its next step; `false` when it is unknown. A
    /// finished job stays as it ended.
    pub(crate) fn cancel(&self, id: &str) -> bool {
        let mut records = self.records();
        prune(&mut records, Instant::now());
        match records.iter().find(|record| record.view.job == id) {
            Some(record) => {
                record.cancel.store(true, Ordering::Release);
                true
            }
            None => false,
        }
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut Record)) {
        if let Some(record) = self
            .records()
            .iter_mut()
            .find(|record| record.view.job == id)
        {
            if record.finished_at.is_none() {
                change(record);
            }
        }
    }
}

fn prune(records: &mut Vec<Record>, now: Instant) {
    records.retain(|record| {
        record
            .finished_at
            .is_none_or(|finished| now.saturating_duration_since(finished) < KEEP_FINISHED)
    });
}

/// The running job's side: reports progress and notices a cancel.
pub(crate) struct JobHandle {
    jobs: Arc<Jobs>,
    id: String,
    cancel: Arc<AtomicBool>,
}

impl JobHandle {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    /// Move on to `step`, unless the job was cancelled meanwhile.
    pub(crate) fn step(&self, step: Step) -> Result<(), Failure> {
        if self.cancelled() {
            return Err(Failure::cancelled());
        }
        self.jobs.update(&self.id, |record| record.view.step = step);
        Ok(())
    }

    /// Move on to `step` even when cancelled: for a step that must finish
    /// what the one before began (starting a copy just installed).
    pub(crate) fn enter(&self, step: Step) {
        self.jobs.update(&self.id, |record| record.view.step = step);
    }

    /// The server the job works on, once known.
    pub(crate) fn server(&self, id: &str) {
        self.jobs.update(&self.id, |record| {
            record.view.server_id = Some(id.to_owned());
        });
    }

    /// The version the job installs, once known.
    pub(crate) fn version(&self, version: &str) {
        self.jobs.update(&self.id, |record| {
            record.view.version = Some(version.to_owned());
        });
    }

    /// `done` bytes of the download have arrived, of `total`.
    pub(crate) fn progress(&self, done: u64, total: Option<u64>) {
        self.jobs.update(&self.id, |record| {
            record.view.progress = Some(Progress { done, total });
        });
    }

    /// A job with no plugin server to report (Uninstall) ended: done,
    /// cancelled, or failed.
    pub(crate) fn finish_plain(&self, result: Result<(), Failure>) {
        self.jobs.update(&self.id, |record| {
            match result {
                Ok(()) => record.view.step = Step::Done,
                Err(failure) if failure.code == super::CANCELLED => {
                    record.view.step = Step::Cancelled;
                    record.view.error = Some(failure);
                }
                Err(failure) => {
                    record.view.step = Step::Failed;
                    record.view.error = Some(failure);
                }
            }
            record.finished_at = Some(Instant::now());
        });
    }

    /// The job ended: done (approved or with the reason it was not),
    /// cancelled, or failed.
    pub(crate) fn finish(&self, result: Result<Outcome, Failure>) {
        self.finish_at(result, Instant::now());
    }

    fn finish_at(&self, result: Result<Outcome, Failure>, now: Instant) {
        self.jobs.update(&self.id, |record| {
            match result {
                Ok(outcome) => {
                    record.view.step = Step::Done;
                    record.view.server_id = Some(outcome.server_id);
                    record.view.approved = Some(outcome.approved);
                    record.view.reason = outcome.reason;
                }
                Err(failure) if failure.code == super::CANCELLED => {
                    record.view.step = Step::Cancelled;
                    record.view.error = Some(failure);
                }
                Err(failure) => {
                    record.view.step = Step::Failed;
                    record.view.error = Some(failure);
                }
            }
            record.finished_at = Some(now);
        });
    }
}

/// A job whose task ended without finishing it (it stopped unexpectedly)
/// must not keep every other job waiting.
impl Drop for JobHandle {
    fn drop(&mut self) {
        self.finish(Err(Failure::new(
            super::STOPPED,
            "This stopped unexpectedly; try again",
        )));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code
mod tests {
    use super::*;

    fn done(server: &str) -> Result<Outcome, Failure> {
        Ok(Outcome {
            server_id: server.into(),
            approved: true,
            reason: None,
        })
    }

    #[test]
    fn one_job_at_a_time() {
        let jobs = Arc::new(Jobs::default());
        let first = jobs.begin(OfficialPlugin::Motion, "enable").unwrap();
        let busy = jobs
            .begin(OfficialPlugin::Detect, "enable")
            .err()
            .expect("busy");
        assert_eq!(busy.code, "busy");
        assert!(
            busy.message.contains("NeuroWatch Motion"),
            "{}",
            busy.message
        );
        first.step(Step::Checking).unwrap();
        first.server("nw.motion");
        assert_eq!(jobs.get(first.id()).unwrap().step, Step::Checking);
        first.finish(done("nw.motion"));
        let view = jobs.get(first.id()).unwrap();
        assert_eq!(view.step, Step::Done);
        assert_eq!(view.approved, Some(true));
        assert_eq!(view.plugin, "nw.motion");
        assert_eq!(view.action, "enable");
        // Finished: another may start, and the first is still readable.
        let second = jobs.begin(OfficialPlugin::Detect, "enable").unwrap();
        assert_ne!(second.id(), first.id());
        assert_eq!(jobs.latest(OfficialPlugin::Motion).unwrap().job, first.id());
        assert_eq!(
            jobs.latest(OfficialPlugin::Detect).unwrap().job,
            second.id()
        );
        // A finished job does not change any more.
        first.finish(Err(Failure::new("did_not_start", "late")));
        assert_eq!(jobs.get(first.id()).unwrap().step, Step::Done);
    }

    #[test]
    fn a_cancel_is_honoured_at_the_next_step() {
        let jobs = Arc::new(Jobs::default());
        let job = jobs.begin(OfficialPlugin::Detect, "enable").unwrap();
        assert!(!jobs.cancel("unknown"));
        assert!(jobs.cancel(job.id()));
        assert!(job.cancelled());
        let stopped = job.step(Step::Adding).unwrap_err();
        assert_eq!(stopped.code, "cancelled");
        assert_eq!(jobs.get(job.id()).unwrap().step, Step::Starting);
        job.finish(Err(stopped));
        let view = jobs.get(job.id()).unwrap();
        assert_eq!(view.step, Step::Cancelled);
        assert_eq!(view.error.unwrap().code, "cancelled");
        // Cancelling a finished job changes nothing.
        assert!(jobs.cancel(job.id()));
        assert_eq!(jobs.get(job.id()).unwrap().step, Step::Cancelled);
        let failed = jobs.begin(OfficialPlugin::Detect, "enable").unwrap();
        failed.finish(Err(Failure::new("did_not_start", "No")));
        let view = jobs.get(failed.id()).unwrap();
        assert_eq!(view.step, Step::Failed);
        assert_eq!(view.error.unwrap().message, "No");
    }

    #[test]
    fn finished_jobs_are_kept_ten_minutes() {
        let jobs = Arc::new(Jobs::default());
        let start = Instant::now();
        let job = jobs
            .begin_at(OfficialPlugin::Motion, "enable", start)
            .unwrap();
        job.finish_at(done("nw.motion"), start);
        let id = job.id().to_owned();
        let almost = start + KEEP_FINISHED - Duration::from_secs(1);
        assert!(jobs.get_at(&id, almost).is_some());
        assert!(jobs.get_at(&id, start + KEEP_FINISHED).is_none());
        assert!(jobs.latest(OfficialPlugin::Motion).is_none());
        // A running job is never dropped, however long it takes.
        let long = jobs
            .begin_at(OfficialPlugin::Motion, "enable", start)
            .unwrap();
        assert!(jobs.get_at(long.id(), start + KEEP_FINISHED * 3).is_some());
        assert_eq!(
            jobs.begin_at(OfficialPlugin::Detect, "enable", start + KEEP_FINISHED * 3)
                .err()
                .map(|failure| failure.code),
            Some("busy")
        );
    }

    #[test]
    fn downloads_report_their_version_and_bytes() {
        let jobs = Arc::new(Jobs::default());
        let job = jobs.begin(OfficialPlugin::Motion, "install").unwrap();
        assert_eq!(jobs.get(job.id()).unwrap().step, Step::Resolving);
        job.version("0.3.2");
        job.step(Step::Downloading).unwrap();
        job.progress(1024, Some(4096));
        let view = serde_json::to_value(jobs.get(job.id()).unwrap()).unwrap();
        assert_eq!(view["step"], "downloading");
        assert_eq!(view["version"], "0.3.2");
        assert_eq!(
            view["progress"],
            serde_json::json!({"done": 1024, "total": 4096})
        );
        job.progress(2048, None);
        let view = serde_json::to_value(jobs.get(job.id()).unwrap()).unwrap();
        assert_eq!(view["progress"], serde_json::json!({"done": 2048}));
        job.finish(done("nw.motion"));

        // Uninstall: no server to report.
        let removal = jobs.begin(OfficialPlugin::Motion, "uninstall").unwrap();
        assert_eq!(jobs.get(removal.id()).unwrap().step, Step::Removing);
        removal.finish_plain(Ok(()));
        let view = jobs.get(removal.id()).unwrap();
        assert_eq!(view.step, Step::Done);
        assert_eq!((view.server_id, view.approved), (None, None));
        let failed = jobs.begin(OfficialPlugin::Motion, "uninstall").unwrap();
        failed.finish_plain(Err(Failure::cancelled()));
        assert_eq!(jobs.get(failed.id()).unwrap().step, Step::Cancelled);

        // The latest release, as last asked.
        assert_eq!(jobs.known_latest(OfficialPlugin::Detect), None);
        jobs.remember_latest(OfficialPlugin::Detect, "0.2.1");
        jobs.remember_latest(OfficialPlugin::Detect, "0.2.2");
        assert_eq!(
            jobs.known_latest(OfficialPlugin::Detect).as_deref(),
            Some("0.2.2")
        );
        assert_eq!(jobs.known_latest(OfficialPlugin::Motion), None);
    }

    #[test]
    fn a_job_dropped_unfinished_ends_as_failed() {
        let jobs = Arc::new(Jobs::default());
        let job = jobs.begin(OfficialPlugin::Motion, "enable").unwrap();
        let id = job.id().to_owned();
        drop(job);
        let view = jobs.get(&id).unwrap();
        assert_eq!(view.step, Step::Failed);
        assert_eq!(view.error.unwrap().code, "stopped");
        // One that finished keeps its outcome when dropped.
        let finished = jobs.begin(OfficialPlugin::Detect, "enable").unwrap();
        finished.finish(done("nw.detect"));
        let id = finished.id().to_owned();
        drop(finished);
        assert_eq!(jobs.get(&id).unwrap().step, Step::Done);
    }
}
