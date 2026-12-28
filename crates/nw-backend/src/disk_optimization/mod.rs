//! Disk maintenance that can hold recording up: Windows disk
//! defragmentation (Optimize Drives), and on Linux defragmenters, scrubs,
//! `fstrim`, `updatedb`, software RAID and ZFS jobs ([`linux`]).
//!
//! Such jobs keep a disk busy for minutes to hours; continuous video written
//! to the same disk then stalls or slows. This module notices when one
//! **runs** and whether one is **scheduled**, and says so in plain words with
//! what to change:
//!
//! - running, while it can reach a recording drive: one recorder-wide
//!   `recording_warning` event through `crate::events::health` (the existing
//!   kind, so every client, alert rule, MQTT and cloud notice already knows
//!   it), ended when it stops, and a warning on the System Health page
//!   (`stats.get_performance` `disk_optimization`);
//! - scheduled only: an informational note on the System Health page, never
//!   an event, an alert or MQTT's problem sensor (Windows and most Linux
//!   distributions schedule such jobs out of the box; an event for that
//!   would never end).
//!
//! **Windows.** A recording drive that is an SSD (Windows only "retrims"
//! those) or a network share is not affected, and nothing is said for it.
//! The probes ([`windows`]) are read-only Win32 calls that need no
//! administrator rights: a ToolHelp process snapshot (`Defrag.exe`,
//! `dfrgui.exe`), the service manager's status of `defragsvc`, a storage
//! property query for each recording volume's seek penalty (hard disk or
//! SSD), and the Task Scheduler entry `\Microsoft\Windows\Defrag\
//! ScheduledDefrag` read through `schtasks.exe /xml` (no window, killed after
//! [`SCHEDULE_LIMIT`], at most every [`SCHEDULE_EVERY`]; the task's file and
//! its registry cache are admins-only or undocumented).
//!
//! **Linux.** See [`linux`] for the rules; the probes (`linux_probe`) read
//! `/proc`, `/proc/mdstat`, `/proc/self/mountinfo`, `/sys/dev/block` and
//! `/etc/updatedb.conf` as an ordinary user, and run two programs, each with
//! [`SCHEDULE_LIMIT`] and killed after it: `systemctl list-timers` (only on a
//! computer booted with systemd, at most every [`SCHEDULE_EVERY`]) and
//! `zpool status` (only when ZFS is loaded and a recording drive is on it).
//!
//! **Out of the way.** Nothing here touches recording, live view, masks or
//! cameras. A round runs on a thread of its own at the lowest CPU (and on
//! Linux idle I/O) priority, never on the async runtime nor the UI, with
//! [`ROUND_LIMIT`]; one still running is never started twice
//! ([`OneAtATime`]). Rounds are [`POLL`] apart, the first [`FIRST_AFTER`]
//! after the start. Any error, refusal, missing tool or time-out reads as
//! "not known": nothing is reported. On other systems nothing runs.
//!
//! The parsers, the decisions ([`Assessor`], [`linux::LinuxAssessor`]) and
//! the words are pure and tested on every platform.

pub mod linux;
#[cfg(target_os = "linux")]
mod linux_probe;
#[cfg(test)]
mod linux_tests;
#[cfg(test)]
mod tests;
#[cfg(target_os = "windows")]
mod windows;

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::broadcast;

/// Rounds are this far apart: defragmentation runs for many minutes.
pub const POLL: Duration = Duration::from_secs(300);
/// The first round waits this long after the recorder starts.
pub const FIRST_AFTER: Duration = Duration::from_secs(180);
/// A round (processes, service, drives, maybe the schedule) gets this long.
pub const ROUND_LIMIT: Duration = Duration::from_secs(30);
/// The schedule is read again this often (it rarely changes)…
pub const SCHEDULE_EVERY: Duration = Duration::from_secs(6 * 3600);
/// …or this soon after a read that failed.
pub const SCHEDULE_RETRY: Duration = Duration::from_secs(1800);
/// `schtasks.exe` is killed when it takes longer than this.
pub const SCHEDULE_LIMIT: Duration = Duration::from_secs(10);
/// The recording drives' kinds are read again this often, or when the
/// recording locations change.
pub const DRIVES_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The Optimize Drives service alone counts as running after this many
/// rounds in a row (opening the Optimize Drives window starts it too).
const SERVICE_ROUNDS: u32 = 2;
/// Running ends after this many rounds in a row without it.
const CLEAR_ROUNDS: u32 = 2;
/// A round that could read nothing keeps the last finding this many times.
const FAILED_ROUNDS: u32 = 2;
/// The most of a program's output (`schtasks.exe`, `systemctl`, `zpool`)
/// that is read.
#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
const OUTPUT_CAP: u64 = 256 * 1024;

/// The Task Scheduler entry Windows runs Optimize Drives from.
pub const TASK_PATH: &str = r"\Microsoft\Windows\Defrag\ScheduledDefrag";

/// What to do about it, in the user's words.
pub const STEPS: &str = "To keep it off the recording drive: open Optimize Drives (search the \
     Start menu for \"dfrgui\"), select Change settings, select Choose and untick the recording \
     drive, or make it run less often. Or turn off the ScheduledDefrag task in Task Scheduler \
     (Task Scheduler Library > Microsoft > Windows > Defrag).";

/// Why it matters, in the user's words.
pub const WHY: &str = "Defragmentation can interrupt or slow continuous video recording: it keeps \
     the disk busy moving files, so writing video has to wait its turn and can stall.";

/// Which processes of interest run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Processes {
    /// `Defrag.exe`: the scheduled task's (or a command line's) run.
    pub defrag: bool,
    /// `dfrgui.exe`: the Optimize Drives window is open.
    pub optimize_window: bool,
}

/// The Optimize Drives service (`defragsvc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Running,
    /// Stopped, starting, stopping or paused.
    NotRunning,
}

/// How often the scheduled task runs (its maintenance period).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frequency {
    Daily,
    Weekly,
    Monthly,
    EveryDays(u32),
}

/// The scheduled task, as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Enabled(Option<Frequency>),
    /// Only for the drive letters the task's command names (bit 0 is `A:`).
    EnabledOn(Option<Frequency>, u32),
    Disabled,
}

impl Schedule {
    fn frequency(self) -> Option<Frequency> {
        match self {
            Self::Enabled(frequency) | Self::EnabledOn(frequency, _) => frequency,
            Self::Disabled => None,
        }
    }

    /// Whether the task works on `drive`.
    fn covers(self, drive: &Drive) -> bool {
        match self {
            Self::Enabled(_) => true,
            Self::EnabledOn(_, letters) => {
                letter(&drive.volume).is_none_or(|bit| letters & bit != 0)
            }
            Self::Disabled => false,
        }
    }
}

/// The bit of a volume given as `D:` or `D:\`.
fn letter(volume: &str) -> Option<u32> {
    let mut chars = volume.strip_suffix('\\').unwrap_or(volume).chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(c), Some(':'), None) if c.is_ascii_alphabetic() => {
            Some(1 << (c.to_ascii_uppercase() as u32 - 'A' as u32))
        }
        _ => None,
    }
}

/// What kind of drive a recording location is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    /// A spinning disk (it has a seek penalty): defragmented.
    HardDisk,
    /// No seek penalty: Windows only retrims it.
    SolidState,
    /// A network share: the local defragmentation does not reach it.
    Remote,
    /// Could not be told.
    Unknown,
}

impl Media {
    /// Whether defragmentation can slow recording to it.
    pub fn affected(self) -> bool {
        matches!(self, Self::HardDisk | Self::Unknown)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::HardDisk => "hard_disk",
            Self::SolidState => "ssd",
            Self::Remote => "remote",
            Self::Unknown => "unknown",
        }
    }
}

/// A recording location's drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// The recording location.
    pub root: PathBuf,
    /// Its volume as Windows names it (`D:\`), else the location.
    pub volume: String,
    pub media: Media,
}

/// One round's readings; `None` where a probe could not read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observation {
    pub processes: Option<Processes>,
    pub service: Option<Service>,
    pub schedule: Option<Schedule>,
    pub drives: Vec<Drive>,
}

/// What is said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Running now: a warning and an event.
    Running,
    /// Only scheduled: a note.
    Scheduled,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Scheduled => "scheduled",
        }
    }
}

/// The finding: what is said, about which drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub level: Level,
    /// The affected recording drives.
    pub drives: Vec<Drive>,
    /// The whole explanation with what to do.
    pub text: String,
    /// The jobs (or schedules) told about, briefly.
    pub jobs: Vec<String>,
}

impl Status {
    /// `stats.get_performance`'s `disk_optimization`.
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.level.as_str(),
            "text": self.text,
            "drives": self
                .drives
                .iter()
                .map(|d| json!({ "path": d.volume, "media": d.media.as_str() }))
                .collect::<Vec<_>>(),
            "jobs": self.jobs,
        })
    }
}

/// Turns rounds into a [`Status`]: running needs `Defrag.exe` (or the
/// service on [`SERVICE_ROUNDS`] rounds without the Optimize Drives window)
/// and ends after [`CLEAR_ROUNDS`] rounds without it; a round that read
/// nothing keeps the last finding [`FAILED_ROUNDS`] times, then forgets it.
#[derive(Debug, Default)]
pub struct Assessor {
    service_rounds: u32,
    clear_rounds: u32,
    running: bool,
    failed_rounds: u32,
    last: Option<Status>,
}

impl Assessor {
    pub fn observe(&mut self, seen: &Observation) -> Option<Status> {
        // Whether it runs could not be read (a cached schedule is no answer
        // to that): keep the last finding a little, then say nothing.
        if seen.processes.is_none() && seen.service.is_none() {
            self.failed_rounds = self.failed_rounds.saturating_add(1);
            if self.failed_rounds > FAILED_ROUNDS {
                *self = Self::default();
            }
            return self.last.clone();
        }
        self.failed_rounds = 0;
        let window = seen.processes.is_some_and(|p| p.optimize_window);
        if seen.service == Some(Service::Running) && !window {
            self.service_rounds = self.service_rounds.saturating_add(1);
        } else {
            self.service_rounds = 0;
        }
        let now = seen.processes.is_some_and(|p| p.defrag) || self.service_rounds >= SERVICE_ROUNDS;
        if now {
            self.running = true;
            self.clear_rounds = 0;
        } else if self.running {
            self.clear_rounds = self.clear_rounds.saturating_add(1);
            if self.clear_rounds >= CLEAR_ROUNDS {
                self.running = false;
                self.clear_rounds = 0;
            }
        }
        let mut affected: Vec<Drive> = seen
            .drives
            .iter()
            .filter(|d| d.media.affected())
            .cloned()
            .collect();
        if !self.running {
            affected.retain(|d| seen.schedule.is_some_and(|s| s.covers(d)));
        }
        let level = match (affected.is_empty(), self.running) {
            (true, _) => None,
            (false, true) => Some(Level::Running),
            (false, false) => Some(Level::Scheduled),
        };
        self.last = level.map(|level| {
            let frequency = seen.schedule.and_then(Schedule::frequency);
            Status {
                level,
                text: text(level, frequency, &affected),
                drives: affected,
                jobs: vec![match level {
                    Level::Running => "Optimize Drives".to_owned(),
                    Level::Scheduled => TASK_PATH.to_owned(),
                }],
            }
        });
        self.last.clone()
    }
}

/// The explanation for `level`, naming the affected drives.
pub fn text(level: Level, frequency: Option<Frequency>, drives: &[Drive]) -> String {
    let what = match level {
        Level::Running => {
            "Windows disk defragmentation (Optimize Drives) is running on this computer.".to_owned()
        }
        Level::Scheduled => format!(
            "Windows disk defragmentation (Optimize Drives) is scheduled to run {} on this \
             computer.",
            match frequency {
                Some(Frequency::Daily) => "every day".to_owned(),
                Some(Frequency::Weekly) => "every week".to_owned(),
                Some(Frequency::Monthly) => "every month".to_owned(),
                Some(Frequency::EveryDays(days)) => format!("every {days} days"),
                None => "automatically".to_owned(),
            }
        ),
    };
    let named: Vec<String> = drives
        .iter()
        .map(|d| match d.media {
            Media::HardDisk => format!("{} (a hard disk)", d.volume),
            _ => format!(
                "{} (could not tell whether it is a hard disk or an SSD)",
                d.volume
            ),
        })
        .collect();
    let place = match named.as_slice() {
        [] => String::new(),
        [one] => format!(" Recording drive: {one}."),
        many => format!(" Recording drives: {}.", many.join(", ")),
    };
    format!("{what} {WHY}{place} {STEPS}")
}

/// `Defrag.exe` and `dfrgui.exe` among running programs' file names.
pub fn processes_from_names<I, S>(names: I) -> Processes
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut found = Processes::default();
    for name in names {
        let name = name.as_ref().trim();
        // A full path in some snapshots: the file name decides.
        let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
        if file.eq_ignore_ascii_case("defrag.exe") {
            found.defrag = true;
        } else if file.eq_ignore_ascii_case("dfrgui.exe") {
            found.optimize_window = true;
        }
    }
    found
}

/// A Win32 wide string up to its first NUL.
pub fn wide_to_string(wide: &[u16]) -> String {
    let units: Vec<u16> = wide.iter().copied().take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&units)
}

/// The service manager's `dwCurrentState` (`SERVICE_RUNNING` is 4).
pub fn service_from_state(state: u32) -> Service {
    const SERVICE_RUNNING: u32 = 4;
    if state == SERVICE_RUNNING {
        Service::Running
    } else {
        Service::NotRunning
    }
}

/// A drive from `GetDriveTypeW` (`DRIVE_REMOTE` is 4) and the seek penalty
/// the storage stack reported (`None`: it could not be asked).
pub fn media_from(drive_type: u32, seek_penalty: Option<bool>) -> Media {
    const DRIVE_REMOTE: u32 = 4;
    if drive_type == DRIVE_REMOTE {
        return Media::Remote;
    }
    match seek_penalty {
        Some(true) => Media::HardDisk,
        Some(false) => Media::SolidState,
        None => Media::Unknown,
    }
}

/// A location given as a network path (`\\server\share`) is a share whatever
/// a drive query says.
pub fn is_network_path(root: &Path) -> bool {
    let text = root.to_string_lossy();
    let device = text.starts_with(r"\\?\") || text.starts_with(r"\\.\");
    text.starts_with(r"\\?\UNC\")
        || ((text.starts_with(r"\\") || text.starts_with("//")) && !device)
}

/// Decode `schtasks /xml` output: UTF-16 (with or without its byte order
/// mark, as Windows writes it to a pipe or a file) or UTF-8/ANSI.
pub fn decode_output(bytes: &[u8]) -> String {
    let marked = bytes.strip_prefix(&[0xFF, 0xFE]);
    // `<` then NUL, `?` then NUL: UTF-16 without its mark.
    let unmarked = matches!(bytes, [first, 0, _, 0, ..] if *first != 0);
    if marked.is_some() || unmarked {
        let units: Vec<u16> = marked
            .unwrap_or(bytes)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
}

/// The text between `<tag>` and `</tag>` (the first one), trimmed.
fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let after = xml.get(xml.find(&open)? + open.len()..)?;
    let len = after.find(&close)?;
    Some(after.get(..len)?.trim())
}

/// An `xs:boolean`.
fn boolean(text: &str) -> Option<bool> {
    match text {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// An ISO 8601 duration of whole days, weeks or months (`P7D`, `P1W`,
/// `P1M`) as days; `None` for anything else.
fn period_days(text: &str) -> Option<u32> {
    let rest = text.strip_prefix('P')?;
    let unit = rest.chars().last()?;
    let number: u32 = rest.strip_suffix(unit)?.parse().ok()?;
    match unit {
        'D' => Some(number),
        'W' => number.checked_mul(7),
        'M' => number.checked_mul(30),
        _ => None,
    }
    .filter(|days| *days > 0)
}

fn frequency_of(days: u32) -> Frequency {
    match days {
        1 => Frequency::Daily,
        7 => Frequency::Weekly,
        28..=31 => Frequency::Monthly,
        days => Frequency::EveryDays(days),
    }
}

/// The scheduled task from its Task Scheduler XML (`schtasks /query /xml`).
/// `Settings/Enabled` absent means enabled (the schema's default); the
/// frequency is its maintenance period. Anything that is not such a task's
/// XML reads as `None`: not known.
pub fn parse_task_xml(xml: &str) -> Option<Schedule> {
    if !xml.contains("<Task") || !xml.contains("</Task>") {
        return None;
    }
    let settings = element(xml, "Settings")?;
    // The task's own `Enabled` comes before any nested settings block that
    // could hold another, and triggers' `Enabled` are outside `Settings`.
    let enabled = match element(settings, "Enabled") {
        Some(value) => boolean(value)?,
        None => true,
    };
    if !enabled {
        return Some(Schedule::Disabled);
    }
    let frequency = element(settings, "MaintenanceSettings")
        .and_then(|maintenance| element(maintenance, "Period"))
        .and_then(period_days)
        .map(frequency_of);
    Some(match element(xml, "Arguments").and_then(named_letters) {
        Some(letters) => Schedule::EnabledOn(frequency, letters),
        None => Schedule::Enabled(frequency),
    })
}

/// The drives a `defrag.exe` command names (`C: F: -h -o`), when it names
/// drives and nothing else decides: `-c` is all of them, `-e` all but those
/// named, and a volume without a letter is not known here.
fn named_letters(arguments: &str) -> Option<u32> {
    let mut letters = 0;
    for word in arguments.split_whitespace() {
        if let Some(option) = word.strip_prefix(['-', '/']) {
            if ["c", "allvolumes", "e", "volumesexcept"]
                .iter()
                .any(|all| option.eq_ignore_ascii_case(all))
            {
                return None;
            }
        } else {
            letters |= letter(word)?;
        }
    }
    (letters != 0).then_some(letters)
}

/// `schtasks.exe`'s answer: its exit code and output. A missing task, a
/// refusal or a failed run are all "not known".
pub fn schedule_from_schtasks(code: Option<i32>, output: &[u8]) -> Option<Schedule> {
    if code != Some(0) {
        return None;
    }
    parse_task_xml(&decode_output(output))
}

/// Run `command` with its output read (at most `cap` bytes) and kill it
/// when it is not done within `limit`. `None` when it could not be run or
/// took too long. Never waits longer than `limit` plus a moment.
pub fn run_bounded(
    mut command: std::process::Command,
    limit: Duration,
    cap: u64,
) -> Option<(Option<i32>, Vec<u8>)> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + limit;
    let stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(stdout) = stdout {
        let reader = std::thread::Builder::new()
            .name("nw-defrag-read".into())
            .spawn(move || {
                let mut out = Vec::new();
                let _ = stdout.take(cap).read_to_end(&mut out);
                let _ = tx.send(out);
            });
        if reader.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(500));
    let output = rx.recv_timeout(left).ok()?;
    Some((code, output))
}

/// What a round reads besides processes and service.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub read_schedule: bool,
    /// The recording locations whose drives to read; `None`: keep the last.
    pub drives: Option<Vec<PathBuf>>,
}

/// A round's readings: processes and service always, the rest as asked.
#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub processes: Option<Processes>,
    pub service: Option<Service>,
    /// Asked and read (`Some(None)`: asked, not known).
    pub schedule: Option<Option<Schedule>>,
    pub drives: Option<Vec<Drive>>,
}

/// The slow-changing readings kept between rounds.
#[derive(Debug, Default)]
pub struct Cache {
    schedule: Option<Schedule>,
    schedule_due: Option<Instant>,
    drives: Vec<Drive>,
    drives_for: Vec<PathBuf>,
    drives_due: Option<Instant>,
}

impl Cache {
    /// What the next round should read, for these recording locations.
    pub fn request(&self, roots: &[PathBuf], now: Instant) -> Request {
        let due = |at: Option<Instant>| at.is_none_or(|at| now >= at);
        let drives =
            (roots != self.drives_for.as_slice() || due(self.drives_due)).then(|| roots.to_vec());
        Request {
            read_schedule: due(self.schedule_due),
            drives,
        }
    }

    /// Take a round's readings into an [`Observation`]. `reading` is `None`
    /// when the round failed or took too long.
    pub fn merge(
        &mut self,
        asked: &Request,
        reading: Option<Reading>,
        now: Instant,
    ) -> Observation {
        let Some(reading) = reading else {
            if asked.read_schedule {
                self.schedule_due = Some(now + SCHEDULE_RETRY);
            }
            return Observation::default();
        };
        if let Some(schedule) = reading.schedule {
            self.schedule = schedule;
            self.schedule_due = Some(
                now + if schedule.is_some() {
                    SCHEDULE_EVERY
                } else {
                    SCHEDULE_RETRY
                },
            );
        }
        if let (Some(roots), Some(drives)) = (&asked.drives, reading.drives) {
            self.drives = drives;
            self.drives_for = roots.clone();
            self.drives_due = Some(now + DRIVES_EVERY);
        }
        Observation {
            processes: reading.processes,
            service: reading.service,
            schedule: self.schedule,
            drives: self.drives.clone(),
        }
    }
}

/// One round at a time: a round still running (a hung drive query) is
/// never joined by another, which then reads as not known.
#[derive(Debug, Default)]
pub struct OneAtATime {
    busy: Arc<AtomicBool>,
}

impl OneAtATime {
    /// [`bounded`], unless the previous round is still running (`None`).
    pub async fn run<T, F>(&self, probe: F, limit: Duration) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        /// Clears the flag when the round ends, a panic included.
        struct Done(Arc<AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.busy.swap(true, Ordering::AcqRel) {
            return None;
        }
        let done = Done(Arc::clone(&self.busy));
        bounded(
            move || {
                let _done = done;
                probe()
            },
            limit,
        )
        .await
    }
}

/// Run `probe` on a thread of its own and wait at most `limit` for it.
/// `None` when it took too long, panicked or could not start; it is then
/// left to finish alone (its result is dropped).
pub async fn bounded<T, F>(probe: F, limit: Duration) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("nw-defrag-probe".into())
        .spawn(move || {
            let _ = tx.send(probe());
        })
        .ok()?;
    tokio::time::timeout(limit, rx).await.ok()?.ok()
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);
static ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Keep a round's finding, logging when it changes.
#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
fn publish(status: Option<Status>) {
    let mut kept = STATUS.lock().unwrap_or_else(|p| p.into_inner());
    let before = kept.as_ref().map(|status| status.level);
    let after = status.as_ref().map(|status| status.level);
    if before != after {
        match &status {
            Some(status) => tracing::info!(
                state = status.level.as_str(),
                jobs = %status.jobs.join(", "),
                drives = status.drives.len(),
                "Disk maintenance can reach a recording drive"
            ),
            None => tracing::info!("Disk maintenance no longer reported"),
        }
    }
    *kept = status;
}

/// The latest finding (always `None` where nothing is checked).
pub fn current() -> Option<Status> {
    STATUS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The health event's text while disk maintenance runs and can reach a
/// recording drive.
pub fn running_warning() -> Option<String> {
    current()
        .filter(|status| status.level == Level::Running)
        .map(|status| status.text)
}

/// `stats.get_performance`'s `disk_optimization`, when there is a finding.
pub fn status_json() -> Option<Value> {
    current().map(|status| status.to_json())
}

/// The recording locations in use (from the health watch's poll).
pub fn note_recording_roots(roots: &[PathBuf]) {
    let mut kept = ROOTS.lock().unwrap_or_else(|p| p.into_inner());
    if kept.as_slice() != roots {
        *kept = roots.to_vec();
    }
}

#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
fn recording_roots() -> Vec<PathBuf> {
    ROOTS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Start the check in the background (Windows and Linux; elsewhere
/// nothing). Unit tests never start it: they would probe the machine they
/// run on.
pub fn start(shutdown: broadcast::Receiver<()>) {
    if cfg!(test) {
        drop(shutdown);
        return;
    }
    #[cfg(target_os = "windows")]
    {
        tokio::spawn(run(shutdown));
    }
    #[cfg(target_os = "linux")]
    {
        tokio::spawn(linux_probe::run(shutdown));
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    drop(shutdown);
}

#[cfg(target_os = "windows")]
async fn run(mut shutdown: broadcast::Receiver<()>) {
    let rounds = OneAtATime::default();
    let mut cache = Cache::default();
    let mut assessor = Assessor::default();
    let mut wait = FIRST_AFTER;
    loop {
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = shutdown.recv() => return,
        }
        wait = POLL;
        let asked = cache.request(&recording_roots(), Instant::now());
        let request = asked.clone();
        let reading = rounds
            .run(move || windows::read(&request), ROUND_LIMIT)
            .await;
        let seen = cache.merge(&asked, reading, Instant::now());
        publish(assessor.observe(&seen));
    }
}
