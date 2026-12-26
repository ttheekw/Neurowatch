//! Alert notifications: events that match a rule are sent to its channels
//! (this computer's desktop, a webhook, ntfy, Telegram).
//!
//! The service follows the [`EventHub`]: each event that starts (instant
//! events too) is checked against the enabled rules (kind, camera, the
//! rule's local-time windows), then each rule stays quiet for its cooldown
//! per camera. Deliveries go through one bounded queue on their own task,
//! at most [`CHANNEL_RATE`] per channel a minute, with a short timeout; a
//! slow or failing channel never holds up events or recording. Problems that
//! reach many cameras at once (a failed switch) wait [`GROUP_WAIT`] and go
//! out as one alert naming the cameras ([`Grouped`]). An alert about a
//! camera's activity goes out at once; what else that camera's review item
//! fires in the next few seconds (two people and a car) follows as one
//! alert naming them all ([`review`]). The
//! last deliveries are kept for `alerts.history`. Desktop alerts wait in a short
//! numbered list the desktop app reads (`alerts.desktop`); a headless
//! recorder has no desktop and keeps none.
//!
//! A camera's alerts can be snoozed, and a spot of its picture ignored for
//! a kind of object (`alerts.snooze`, `alerts.add_ignore_spot`). Both only
//! keep alerts back: the event is still recorded and listed. What the rules
//! decided for the last [`explain::TRACES`] events is kept for
//! `alerts.explain` ([`explain`]).

mod clip;
pub mod config;
mod deliver;
pub mod explain;
pub mod review;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nw_core::event::{EventKind, EventPhase, EventRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::app_state::AppState;
use crate::events::EventHub;
pub use config::{
    AlertChannel, AlertRule, AlertSnooze, AlertsConfig, ChannelTarget, IgnoreSpot, KEPT_SECRET,
};
pub use explain::{DecisionTrace, EventOutcome, RuleDecision, RuleOutcome};

/// Deliveries per channel per minute; more are skipped (and listed).
pub const CHANNEL_RATE: usize = 20;
const QUEUE: usize = 64;
/// At most this many events wait for a clip at once.
const CLIP_QUEUE: usize = 16;
/// How long a problem with one camera waits for the same one on others, from
/// the last camera that had it. Longer than the 20 s without video after
/// which a silent connection counts as lost (`NO_FRAME_TIMEOUT`): where some
/// connections break at once, the rest follow that much later (256 cameras,
/// 2026-12-15: one, then 255).
const GROUP_WAIT: Duration = Duration::from_secs(30);
/// The longest the first camera's alert waits, however many follow.
const GROUP_WAIT_MAX: Duration = Duration::from_secs(90);
/// Cameras named in one alert; the rest are counted.
const GROUP_NAMES: usize = 20;
const HISTORY: usize = 100;
const DESKTOP: usize = 50;
/// How long a delivery waits for the event's picture to be saved.
const PICTURE_WAIT: Duration = Duration::from_secs(8);
const MAX_PICTURE_BYTES: u64 = 2 * 1024 * 1024;

/// What an alert says.
#[derive(Debug, Clone)]
pub struct Alert {
    pub title: String,
    pub message: String,
    pub event: EventRecord,
    pub camera_name: Option<String>,
    pub rule_name: Option<String>,
    pub test: bool,
    /// The cameras of an alert about several; empty for one.
    pub cameras: Vec<NamedCamera>,
    pub clip_path: Option<String>,
    /// The events of one camera's review item it names, `event` among them;
    /// empty for an alert about one event ([`review`]).
    pub together: Vec<EventRecord>,
}

/// A camera an alert about several is about.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NamedCamera {
    pub id: String,
    pub name: String,
}

/// One delivery, as `alerts.history` lists it (newest first).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Delivery {
    pub at_ms: i64,
    pub channel_id: String,
    pub channel_name: String,
    pub kind: &'static str,
    pub rule: Option<String>,
    pub title: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub test: bool,
}

/// A notification for this computer's desktop.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DesktopAlert {
    pub seq: u64,
    pub at_ms: i64,
    pub title: String,
    pub message: String,
    pub camera_id: Option<String>,
    pub event_id: i64,
    pub kind: &'static str,
    /// The cameras of an alert about several: a user who may see only some
    /// gets it about those (`accounts::access`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cameras: Vec<NamedCamera>,
    /// When the event started.
    pub start_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_path: Option<String>,
    /// It names cameras of the whole recorder (the daily recording proof):
    /// not for a user who may see only some.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub whole_recorder: bool,
}

/// A desktop alert (as JSON) for a user who may see only the cameras `sees`
/// allows; `None` when it is about none of them.
pub fn seen_by(mut alert: Value, sees: impl Fn(&str) -> bool) -> Option<Value> {
    if alert.get("whole_recorder") == Some(&Value::Bool(true)) {
        return None;
    }
    let Some(cameras) = alert.get("cameras") else {
        // Recorder-wide alerts (drive full) are for all.
        let camera = alert.get("camera_id").and_then(Value::as_str);
        return camera.is_none_or(sees).then_some(alert);
    };
    let mut cameras: Vec<NamedCamera> = serde_json::from_value(cameras.clone()).ok()?;
    let all = cameras.len();
    cameras.retain(|camera| sees(&camera.id));
    if cameras.is_empty() {
        return None;
    }
    if cameras.len() < all {
        let what = alert
            .get("kind")
            .and_then(Value::as_str)
            .and_then(EventKind::parse)
            .map_or("Problem", label);
        let start_ms = alert.get("start_ms").and_then(Value::as_i64).unwrap_or(0);
        let (title, message) = about(what, start_ms, &cameras);
        let fields = alert.as_object_mut()?;
        fields.insert("title".into(), title.into());
        fields.insert("message".into(), message.into());
        fields.insert("cameras".into(), serde_json::to_value(&cameras).ok()?);
    }
    Some(alert)
}

/// Title and message of "`what`" on `cameras` since `start_ms`.
fn about(what: &str, start_ms: i64, cameras: &[NamedCamera]) -> (String, String) {
    let since = local_time(start_ms);
    if let [camera] = cameras {
        return (
            format!("{what} · {}", camera.name),
            format!("{what} on {} at {since}", camera.name),
        );
    }
    let count = cameras.len();
    let mut names = cameras
        .iter()
        .take(GROUP_NAMES)
        .map(|camera| camera.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if count > GROUP_NAMES {
        names.push_str(&format!(" and {} more", count - GROUP_NAMES));
    }
    (
        format!("{what} · {count} cameras"),
        format!("{what} on {count} cameras since {since}: {names}"),
    )
}

struct Job {
    channel: AlertChannel,
    alert: Alert,
}

#[derive(Default)]
struct Inner {
    quiet_until: HashMap<(String, String), Instant>,
    sent: HashMap<String, VecDeque<Instant>>,
    history: VecDeque<Delivery>,
    desktop: VecDeque<DesktopAlert>,
    desktop_seq: u64,
    /// What the rules decided for the last events, oldest first.
    traces: VecDeque<DecisionTrace>,
}

pub struct AlertService {
    client: Option<reqwest::Client>,
    inner: Mutex<Inner>,
    jobs: mpsc::Sender<Job>,
    queue: Mutex<Option<mpsc::Receiver<Job>>>,
}

impl Default for AlertService {
    fn default() -> Self {
        let (jobs, queue) = mpsc::channel(QUEUE);
        let client = match reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12))
            .connect_timeout(Duration::from_secs(6))
            .user_agent(concat!("NeuroWatch/", env!("CARGO_PKG_VERSION")))
            .build()
        {
            Ok(client) => Some(client),
            Err(_) => {
                tracing::warn!("HTTP alert client unavailable; delivery disabled");
                None
            }
        };
        Self {
            client,
            inner: Mutex::new(Inner::default()),
            jobs,
            queue: Mutex::new(Some(queue)),
        }
    }
}

pub fn label(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Motion => "Motion",
        EventKind::Intrusion => "Intrusion",
        EventKind::LineCrossing => "Line crossed",
        EventKind::Object => "Object detected",
        EventKind::Tamper => "Camera tampering",
        EventKind::DigitalInput => "Alarm input",
        EventKind::CameraEvent => "Camera event",
        EventKind::CameraOffline => "Camera offline",
        EventKind::RecordingFailed => "Recording failed",
        EventKind::DiskLow => "Recording drive almost full",
        EventKind::StorageMissing => "Recording storage missing",
        EventKind::PluginOffline => "Plugin offline",
        EventKind::BackupFailed => "Cloud Backup failed",
        EventKind::BackupStreamChanged => "Backup stream changed",
        EventKind::PluginLagging => "Plugin connection too slow",
        EventKind::RecordingWarning => "Recording problem",
        EventKind::ArchiveFailed => "Archive failing",
        EventKind::IndexFailed => "Recording index not written",
        EventKind::CameraMoved => "Camera address changed",
        EventKind::BackendStarted => "Recorder started",
        EventKind::Bookmark => "Bookmark",
    }
}

/// "17 Oct 11:07:32" on the recorder's local clock.
pub fn local_time(ms: i64) -> String {
    let utc = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let local = local_offset(utc).map_or(utc, |offset| utc.to_offset(offset));
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:02}:{:02}:{:02}",
        local.day(),
        months
            .get(usize::from(u8::from(local.month())) - 1)
            .copied()
            .unwrap_or_default(),
        local.hour(),
        local.minute(),
        local.second()
    )
}

/// The recorder's offset from UTC at `at`: the time zone setting, else the
/// system zone (`crate::local_time`).
fn local_offset(at: time::OffsetDateTime) -> Option<time::UtcOffset> {
    crate::local_time::offset_at(at)
}

/// The alert an event sends.
pub fn alert_for(event: &EventRecord, camera_name: Option<&str>, rule: Option<&str>) -> Alert {
    // A plugin's own class names the event: "Forklift detected".
    let named = (event.kind == EventKind::Object)
        .then_some(event.detail.as_deref())
        .flatten()
        .filter(|d| !d.is_empty());
    let what = match named {
        Some(class) => format!("{class} detected"),
        None => label(event.kind).to_owned(),
    };
    let place = camera_name.unwrap_or("Recorder");
    let mut message = format!("{what} on {place} at {}", local_time(event.start_ms));
    if let Some(detail) = event
        .detail
        .as_deref()
        .filter(|d| named.is_none() && !d.is_empty() && Some(*d) != camera_name)
    {
        message.push_str(&format!(": {detail}"));
    }
    Alert {
        title: format!("{what} · {place}"),
        message,
        event: event.clone(),
        camera_name: camera_name.map(str::to_owned),
        rule_name: rule.map(str::to_owned),
        test: false,
        cameras: Vec::new(),
        clip_path: None,
        together: Vec::new(),
    }
}

/// Problems one cause gives many cameras at once.
fn is_shared_problem(event: &EventRecord) -> bool {
    event.camera_id.is_some()
        && matches!(
            event.kind,
            EventKind::CameraOffline
                | EventKind::RecordingFailed
                | EventKind::RecordingWarning
                | EventKind::BackupFailed
                | EventKind::PluginLagging
        )
}

/// Alerts about single cameras, waiting for the same problem on others.
#[derive(Default)]
struct Grouped {
    waiting: Vec<(AlertChannel, Alert)>,
    first: Option<Instant>,
    due: Option<Instant>,
}

impl Grouped {
    fn add(&mut self, channel: AlertChannel, alert: Alert, now: Instant) {
        let first = *self.first.get_or_insert(now);
        self.due = Some((now + GROUP_WAIT).min(first + GROUP_WAIT_MAX));
        self.waiting.push((channel, alert));
    }

    /// Everything waiting: one alert for each channel and kind of problem.
    fn take(&mut self) -> Vec<(AlertChannel, Alert)> {
        (self.first, self.due) = (None, None);
        let mut groups: Vec<(AlertChannel, Vec<Alert>)> = Vec::new();
        for (channel, alert) in std::mem::take(&mut self.waiting) {
            let same = groups.iter_mut().find(|(other, alerts)| {
                other.id == channel.id
                    && alerts
                        .first()
                        .is_some_and(|first| first.event.kind == alert.event.kind)
            });
            match same {
                Some((_, alerts)) => {
                    // A camera that came back and left again counts once.
                    if !alerts
                        .iter()
                        .any(|a| a.event.camera_id == alert.event.camera_id)
                    {
                        alerts.push(alert);
                    }
                }
                None => groups.push((channel, vec![alert])),
            }
        }
        groups
            .into_iter()
            .filter_map(|(channel, alerts)| Some((channel, combined(alerts)?)))
            .collect()
    }
}

/// One alert for several cameras with the same problem; a single one stays
/// as it is.
fn combined(mut alerts: Vec<Alert>) -> Option<Alert> {
    if alerts.len() < 2 {
        return alerts.pop();
    }
    let cameras: Vec<NamedCamera> = alerts
        .iter()
        .filter_map(|alert| {
            let id = alert.event.camera_id.clone()?;
            let name = alert.camera_name.clone().unwrap_or_else(|| id.clone());
            Some(NamedCamera { id, name })
        })
        .collect();
    let first = alerts.into_iter().next()?;
    let (title, message) = about(label(first.event.kind), first.event.start_ms, &cameras);
    let mut event = first.event;
    event.camera_id = None;
    event.detail = None;
    Some(Alert {
        title,
        message,
        event,
        camera_name: None,
        rule_name: first.rule_name,
        test: false,
        cameras,
        clip_path: None,
        together: Vec::new(),
    })
}

fn now_ms() -> i64 {
    crate::events::now_ms()
}

/// The rule name a notice that is about no event goes out under
/// ([`AlertService::send_notice`]).
pub const NOTICE_RULE: &str = "Daily recording proof";

/// The event of an alert that is about no event of its own (a test, a
/// notice): the recorder, now.
fn system_event() -> EventRecord {
    EventRecord {
        id: 0,
        camera_id: None,
        kind: EventKind::BackendStarted,
        source: nw_core::event::EventSource::System,
        start_ms: now_ms(),
        end_ms: Some(now_ms()),
        topic: None,
        score: None,
        zones: Vec::new(),
        bbox: None,
        thumbnail: None,
        detail: None,
        acknowledged: false,
        kept: false,
        detection: false,
        legacy: false,
    }
}

/// Whether `event`'s alerts are kept back at `now_ms`: its camera snoozed,
/// else the event in an ignored spot. Both hold back only what a camera sees
/// (motion, a detection): a camera covered, offline, moved or not recording
/// always alerts.
fn quieted(
    config: &AlertsConfig,
    event: &EventRecord,
    now_ms: i64,
) -> Option<(EventOutcome, RuleOutcome)> {
    if !event.kind.is_activity() {
        return None;
    }
    if let Some(until_ms) = config.snoozed_until(event.camera_id.as_deref(), now_ms) {
        return Some((
            EventOutcome::Snoozed { until_ms },
            RuleOutcome::Snoozed { until_ms },
        ));
    }
    config.matching_spot(event).map(|spot| ignored(&spot.id))
}

fn ignored(spot_id: &str) -> (EventOutcome, RuleOutcome) {
    let spot_id = spot_id.to_owned();
    (
        EventOutcome::IgnoredSpot {
            spot_id: spot_id.clone(),
        },
        RuleOutcome::IgnoredSpot { spot_id },
    )
}

/// What the rules would decide for `event` under the current `config`, at the
/// event's start for the rules' hours. A snooze or an ignored spot of today
/// says nothing about an event from before it, so snoozes are left out and a
/// spot counts only from when it was added. Pure:
/// no cooldown or follow-up is read or used up, and nothing is kept. For an
/// event whose decision is no longer kept ([`AlertService::trace`]).
pub fn explain_now(config: &AlertsConfig, event: &EventRecord, now_ms: i64) -> DecisionTrace {
    let local = crate::local_time::calendar_at(event.start_ms.div_euclid(1000));
    explain_at(config, event, now_ms, local)
}

/// [`explain_now`] with the local weekday and minute of the event's start.
fn explain_at(
    config: &AlertsConfig,
    event: &EventRecord,
    now_ms: i64,
    local: Option<(u8, usize)>,
) -> DecisionTrace {
    let mut trace = DecisionTrace::of(event, now_ms, true);
    if event.detection {
        trace.event_outcome = Some(EventOutcome::Detection);
        return trace;
    }
    if config.rules.is_empty() {
        trace.event_outcome = Some(EventOutcome::NoRules);
        return trace;
    }
    let quieted = config
        .matching_spot(event)
        .filter(|spot| spot.created_at_ms.is_none_or(|at| at <= event.start_ms))
        .map(|spot| ignored(&spot.id));
    for rule in &config.rules {
        if let Some(why) = rule.mismatch(event) {
            trace.decide(rule, why);
            continue;
        }
        if let Some(why) = off_hours(rule, local) {
            trace.decide(rule, why);
            continue;
        }
        if let Some((_, why)) = &quieted {
            trace.decide(rule, why.clone());
            continue;
        }
        let channels: Vec<String> = config
            .channels
            .iter()
            .filter(|c| c.enabled && rule.channels.contains(&c.id))
            .map(|c| c.name.clone())
            .collect();
        if channels.is_empty() {
            trace.decide(rule, RuleOutcome::NoEnabledChannels);
        } else {
            trace.fired = true;
            trace.decide(rule, RuleOutcome::WouldFire { channels });
        }
    }
    trace.quieted_by(quieted);
    trace
}

/// Why a rule with hours stays quiet at local `day`/`minute`: outside them,
/// or (without a clock) not knowing; `None` when it is active.
fn off_hours(rule: &AlertRule, local: Option<(u8, usize)>) -> Option<RuleOutcome> {
    match local {
        Some((day, minute)) => {
            (!rule.active_at(day, minute)).then_some(RuleOutcome::OutsideSchedule)
        }
        None => (!rule.schedule.is_empty()).then_some(RuleOutcome::NoClock),
    }
}

impl AlertService {
    async fn send_http(
        &self,
        target: &ChannelTarget,
        alert: &Alert,
        picture: Option<&[u8]>,
    ) -> Result<(), String> {
        let client = self
            .client
            .as_ref()
            .ok_or("HTTP alert client is unavailable")?;
        deliver::deliver_with_clip(client, target, alert, picture).await
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, delivery: Delivery) {
        if !delivery.ok {
            tracing::warn!(channel = %delivery.channel_name, error = ?delivery.error, "Alert not delivered");
        }
        let mut inner = self.lock();
        inner.history.push_front(delivery);
        inner.history.truncate(HISTORY);
    }

    fn delivery(channel: &AlertChannel, alert: &Alert, result: Result<(), String>) -> Delivery {
        Delivery {
            at_ms: now_ms(),
            channel_id: channel.id.clone(),
            channel_name: channel.name.clone(),
            kind: channel.target.kind(),
            rule: alert.rule_name.clone(),
            title: alert.title.clone(),
            ok: result.is_ok(),
            error: result.err(),
            test: alert.test,
        }
    }

    fn push_desktop(&self, alert: &Alert) {
        let mut inner = self.lock();
        inner.desktop_seq += 1;
        let entry = DesktopAlert {
            seq: inner.desktop_seq,
            at_ms: now_ms(),
            title: alert.title.clone(),
            message: if alert.clip_path.is_some() {
                format!("{}\nClick to open the event clip.", alert.message)
            } else {
                alert.message.clone()
            },
            camera_id: alert.event.camera_id.clone(),
            event_id: alert.event.id,
            kind: alert.event.kind.as_str(),
            cameras: alert.cameras.clone(),
            start_ms: alert.event.start_ms,
            clip_path: alert.clip_path.clone(),
            whole_recorder: alert.rule_name.as_deref() == Some(NOTICE_RULE),
        };
        inner.desktop.push_back(entry);
        while inner.desktop.len() > DESKTOP {
            inner.desktop.pop_front();
        }
    }

    /// Desktop alerts after `after` (none without it), and the latest number.
    pub fn desktop_since(&self, after: Option<u64>) -> (u64, Vec<DesktopAlert>) {
        let inner = self.lock();
        let alerts = match after {
            Some(after) => inner
                .desktop
                .iter()
                .filter(|a| a.seq > after)
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        (inner.desktop_seq, alerts)
    }

    pub fn history(&self, limit: usize) -> Vec<Delivery> {
        self.lock().history.iter().take(limit).cloned().collect()
    }

    /// Whether the rule may fire for this camera now (and starts its quiet
    /// time), else how much of its quiet time is left.
    fn take_turn(&self, rule: &AlertRule, camera: &str, now: Instant) -> Result<(), Duration> {
        let mut inner = self.lock();
        let key = (rule.id.clone(), camera.to_owned());
        if let Some(until) = inner.quiet_until.get(&key).filter(|until| **until > now) {
            return Err(until.duration_since(now));
        }
        inner
            .quiet_until
            .insert(key, now + Duration::from_secs(u64::from(rule.cooldown_sec)));
        Ok(())
    }

    /// Keep what the rules decided for an event, in place of an older
    /// decision for it; the oldest goes past [`explain::TRACES`].
    fn remember(&self, trace: DecisionTrace) {
        let mut inner = self.lock();
        if let Some(at) = inner
            .traces
            .iter()
            .position(|kept| kept.event_id == trace.event_id)
        {
            inner.traces.remove(at);
        }
        inner.traces.push_back(trace);
        while inner.traces.len() > explain::TRACES {
            inner.traces.pop_front();
        }
    }

    /// What the rules decided for `event_id`, while it is still kept.
    pub fn trace(&self, event_id: i64) -> Option<DecisionTrace> {
        self.lock()
            .traces
            .iter()
            .rev()
            .find(|trace| trace.event_id == event_id)
            .cloned()
    }

    /// Whether the channel may send another this minute (and counts it).
    fn within_rate(&self, channel: &str, now: Instant) -> bool {
        let mut inner = self.lock();
        let sent = inner.sent.entry(channel.to_owned()).or_default();
        while sent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(60))
        {
            sent.pop_front();
        }
        if sent.len() >= CHANNEL_RATE {
            return false;
        }
        sent.push_back(now);
        true
    }

    /// The alerts an event sends: (channel, alert) for every matching rule.
    pub fn route(
        &self,
        config: &AlertsConfig,
        names: &HashMap<String, String>,
        event: &EventRecord,
        local: Option<(u8, usize)>,
        now: Instant,
    ) -> Vec<(AlertChannel, Alert)> {
        self.route_by(config, names, event, local, now, |_| review::Turn::Take)
            .0
    }

    /// [`Self::route`], asking `turn` first whether each matching rule fires
    /// as usual (its cooldown), joins the camera's follow-up, or stays quiet; also
    /// the ids of the rules that fired.
    pub fn route_by(
        &self,
        config: &AlertsConfig,
        names: &HashMap<String, String>,
        event: &EventRecord,
        local: Option<(u8, usize)>,
        now: Instant,
        mut turn: impl FnMut(&AlertRule) -> review::Turn,
    ) -> (Vec<(AlertChannel, Alert)>, Vec<String>) {
        let decided_at = now_ms();
        let mut trace = DecisionTrace::of(event, decided_at, false);
        // A detection is recorded and listed, never alerted.
        if event.detection {
            trace.event_outcome = Some(EventOutcome::Detection);
            self.remember(trace);
            return (Vec::new(), Vec::new());
        }
        if config.rules.is_empty() {
            trace.event_outcome = Some(EventOutcome::NoRules);
        }
        let camera = event.camera_id.as_deref();
        // A snooze or an ignored spot keeps the alert back; it uses up no
        // rule's cooldown and no follow-up, so the next event after it ends
        // alerts as usual.
        let quieted = quieted(config, event, decided_at);
        let mut out: Vec<(AlertChannel, Alert)> = Vec::new();
        let mut fired = Vec::new();
        for rule in &config.rules {
            if let Some(why) = rule.mismatch(event) {
                trace.decide(rule, why);
                continue;
            }
            if let Some(why) = off_hours(rule, local) {
                trace.decide(rule, why);
                continue;
            }
            if let Some((_, why)) = &quieted {
                trace.decide(rule, why.clone());
                continue;
            }
            let joined = match turn(rule) {
                review::Turn::Skip => {
                    trace.decide(rule, RuleOutcome::AlreadySentInItem);
                    continue;
                }
                review::Turn::Join => true,
                review::Turn::Take => match self.take_turn(rule, camera.unwrap_or(""), now) {
                    Ok(()) => false,
                    Err(left) => {
                        let remaining_sec = left.as_secs() + u64::from(left.subsec_nanos() > 0);
                        trace.decide(rule, RuleOutcome::Cooldown { remaining_sec });
                        continue;
                    }
                },
            };
            fired.push(rule.id.clone());
            let name = camera.and_then(|id| names.get(id)).map(String::as_str);
            let alert = alert_for(event, name.or(camera), Some(&rule.name));
            let mut reached = Vec::new();
            for channel in config
                .channels
                .iter()
                .filter(|c| c.enabled && rule.channels.contains(&c.id))
            {
                reached.push(channel.name.clone());
                // Two rules matching one event send each channel one alert.
                if out.iter().any(|(sent, _)| sent.id == channel.id) {
                    continue;
                }
                out.push((channel.clone(), alert.clone()));
            }
            let outcome = if reached.is_empty() {
                RuleOutcome::NoEnabledChannels
            } else {
                RuleOutcome::Fired {
                    channels: reached,
                    joined,
                }
            };
            trace.decide(rule, outcome);
        }
        trace.fired = !out.is_empty();
        trace.quieted_by(quieted);
        self.remember(trace);
        (out, fired)
    }

    /// Send alerts that are ready: at once, or, on a channel that attaches the
    /// event's clip, once that clip is made (one clip an event, whatever the
    /// number of channels). A follow-up carries the clip of the event it shows.
    fn send_ready(
        &self,
        state: &Arc<RwLock<AppState>>,
        clips: &mut tokio::task::JoinSet<Vec<(AlertChannel, Alert)>>,
        ready: Vec<(AlertChannel, Alert)>,
        headless: bool,
    ) {
        let mut delayed: Vec<Vec<(AlertChannel, Alert)>> = Vec::new();
        for (channel, alert) in ready {
            let wants_clip = channel.attach_clip
                && clip::eligible(&alert.event)
                && !(headless && matches!(channel.target, ChannelTarget::Desktop));
            let queued = delayed.len();
            let same_event = delayed.iter_mut().find(|batch| {
                batch
                    .first()
                    .is_some_and(|(_, a)| a.event.id == alert.event.id)
            });
            match same_event {
                Some(batch) if wants_clip => batch.push((channel, alert)),
                None if wants_clip && clips.len() + queued < CLIP_QUEUE => {
                    delayed.push(vec![(channel, alert)]);
                }
                _ => self.dispatch(channel, alert, headless),
            }
        }
        for mut batch in delayed {
            let state = Arc::clone(state);
            clips.spawn(async move {
                let path = match batch.first() {
                    Some((_, alert)) => clip::make(&state, alert).await,
                    None => None,
                };
                for (_, alert) in &mut batch {
                    alert.clip_path = path.clone();
                }
                batch
            });
        }
    }

    fn dispatch(&self, channel: AlertChannel, alert: Alert, headless: bool) {
        if matches!(channel.target, ChannelTarget::Desktop) {
            let result = if headless {
                Err("this recorder runs without a desktop".to_owned())
            } else {
                self.push_desktop(&alert);
                Ok(())
            };
            self.record(Self::delivery(&channel, &alert, result));
            return;
        }
        if let Err(error) = self.jobs.try_send(Job { channel, alert }) {
            let job = match error {
                mpsc::error::TrySendError::Full(job) | mpsc::error::TrySendError::Closed(job) => {
                    job
                }
            };
            self.record(Self::delivery(
                &job.channel,
                &job.alert,
                Err("too many alerts waiting; skipped".into()),
            ));
        }
    }

    /// Send a test alert to `channel` now, and say how it went.
    pub async fn test(
        &self,
        channel: &AlertChannel,
        site: &str,
        headless: bool,
    ) -> Result<(), String> {
        let event = system_event();
        let alert = Alert {
            title: format!("Test alert · {site}"),
            message: format!(
                "NeuroWatch can reach {} at {}.",
                channel.name,
                local_time(event.start_ms)
            ),
            event,
            camera_name: None,
            rule_name: None,
            test: true,
            cameras: Vec::new(),
            clip_path: None,
            together: Vec::new(),
        };
        let result = self.send_now(channel, &alert, headless).await;
        self.record(Self::delivery(channel, &alert, result.clone()));
        result
    }

    /// `alert` to `channel` at once, outside the queue (a test, a notice).
    async fn send_now(
        &self,
        channel: &AlertChannel,
        alert: &Alert,
        headless: bool,
    ) -> Result<(), String> {
        match &channel.target {
            ChannelTarget::Desktop if headless => {
                Err("this recorder runs without a desktop".to_owned())
            }
            ChannelTarget::Desktop => {
                self.push_desktop(alert);
                Ok(())
            }
            target => self.send_http(target, alert, None).await,
        }
    }

    /// Send a message that is about no event (the daily recording proof,
    /// `recording::proof`) to every one of `channels` now, side by side, and
    /// say how each went; each delivery is listed in `alerts.history`, under
    /// the rule name [`NOTICE_RULE`]. Without a channel it goes to this
    /// computer's desktop, when a desktop runs.
    pub async fn send_notice(
        &self,
        channels: &[AlertChannel],
        title: &str,
        message: &str,
        headless: bool,
        test: bool,
    ) -> Vec<Delivery> {
        let alert = Alert {
            title: title.to_owned(),
            message: message.to_owned(),
            event: system_event(),
            camera_name: None,
            rule_name: Some(NOTICE_RULE.to_owned()),
            test,
            cameras: Vec::new(),
            clip_path: None,
            together: Vec::new(),
        };
        let mut targets = channels.to_vec();
        if targets.is_empty() && !headless {
            targets.push(AlertChannel {
                id: "desktop".into(),
                name: "This computer".into(),
                enabled: true,
                attach_picture: false,
                attach_clip: false,
                target: ChannelTarget::Desktop,
            });
        }
        let sends = targets.iter().map(|channel| {
            let alert = &alert;
            async move {
                let result = self.send_now(channel, alert, headless).await;
                let delivery = Self::delivery(channel, alert, result);
                self.record(delivery.clone());
                delivery
            }
        });
        futures_util::future::join_all(sends).await
    }

    /// Follow the hub until shutdown: route new events, deliver queued alerts.
    pub async fn run(
        self: Arc<Self>,
        state: Arc<RwLock<AppState>>,
        hub: Arc<EventHub>,
        mut shutdown: broadcast::Receiver<()>,
    ) {
        let Some(mut queue) = self.queue.lock().ok().and_then(|mut q| q.take()) else {
            return;
        };
        let worker = {
            let service = Arc::clone(&self);
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                while let Some(job) = queue.recv().await {
                    service.send(&state, job).await;
                }
            })
        };
        let mut notices = hub.subscribe();
        let mut detections = DetectionWatch::default();
        let mut grouped = Grouped::default();
        let mut clips = tokio::task::JoinSet::<Vec<(AlertChannel, Alert)>>::new();
        let mut reviews = review::ReviewAlerts::default();
        loop {
            let due = match (grouped.due, reviews.due()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            tokio::select! {
                _ = shutdown.recv() => {
                    // Follow-ups held for a review item are not lost on the way out.
                    let headless = state.read().await.headless();
                    for (channel, alert) in reviews.take_all() {
                        self.dispatch(channel, alert, headless);
                    }
                    break;
                }
                Some(result) = clips.join_next(), if !clips.is_empty() => {
                    if let Ok(routes) = result {
                        let (headless, current_channels) = {
                            let st = state.read().await;
                            (st.headless(), st.config.alerts.channels.clone())
                        };
                        for (channel, alert) in routes {
                            // A destination may have been changed or disabled during the wait.
                            if !current_channels.contains(&channel) {
                                continue;
                            }
                            self.dispatch(channel, alert, headless);
                        }
                    }
                }
                () = async {
                    match due {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let headless = state.read().await.headless();
                    let now = Instant::now();
                    if grouped.due.is_some_and(|at| at <= now) {
                        for (channel, alert) in grouped.take() {
                            self.dispatch(channel, alert, headless);
                        }
                    }
                    self.send_ready(&state, &mut clips, reviews.take_due(now), headless);
                }
                notice = notices.recv() => match notice {
                    Ok(notice) => {
                        reviews.follow(&notice);
                        if !detections.should_route(&notice) {
                            continue;
                        }
                        let (config, names, headless) = {
                            let st = state.read().await;
                            let names = st.config.cameras.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
                            (st.config.alerts.clone(), names, st.headless())
                        };
                        if config.rules.is_empty() {
                            continue;
                        }
                        let local = crate::recording::policy::local_calendar();
                        let event = &notice.event;
                        let now = Instant::now();
                        if crate::events::review::grouped(event) {
                            // The first alert at once; the rest of the camera's review item follows as one.
                            let (routed, rules) = self.route_by(&config, &names, event, local, now, |rule| reviews.turn(event, rule, now));
                            let ready = reviews.hold(event, &rules, routed, now);
                            self.send_ready(&state, &mut clips, ready, headless);
                            continue;
                        }
                        let mut ready = Vec::new();
                        for (channel, alert) in self.route(&config, &names, event, local, now) {
                            if is_shared_problem(event) {
                                grouped.add(channel, alert, now);
                            } else {
                                ready.push((channel, alert));
                            }
                        }
                        self.send_ready(&state, &mut clips, ready, headless);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "Alerts fell behind the events; some were not checked");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        clips.abort_all();
        worker.abort();
    }

    async fn send(&self, state: &Arc<RwLock<AppState>>, job: Job) {
        if !self.within_rate(&job.channel.id, Instant::now()) {
            self.record(Self::delivery(
                &job.channel,
                &job.alert,
                Err(format!("more than {CHANNEL_RATE} alerts a minute; skipped")),
            ));
            return;
        }
        let picture = if (job.channel.attach_picture || job.channel.attach_clip)
            && job.alert.event.camera_id.is_some()
        {
            picture(state, job.alert.event.id).await
        } else {
            None
        };
        let result = self
            .send_http(&job.channel.target, &job.alert, picture.as_deref())
            .await;
        self.record(Self::delivery(&job.channel, &job.alert, result));
    }
}

/// Most detections followed at once while they may be upgraded to alerts.
const MAX_WATCHED_DETECTIONS: usize = 4096;

/// Decides which hub notices the alert rules look at: an event's start, and
/// the update that upgrades a detection to an alert (once, as if it had just
/// started). A detection that never upgrades, and an alert that already
/// fired, never route again.
#[derive(Debug, Default)]
pub(crate) struct DetectionWatch {
    detections: std::collections::HashSet<i64>,
}

impl DetectionWatch {
    pub(crate) fn should_route(&mut self, notice: &nw_core::event::EventNotice) -> bool {
        let event = &notice.event;
        match notice.phase {
            EventPhase::Start => {
                if event.detection {
                    if self.detections.len() < MAX_WATCHED_DETECTIONS {
                        self.detections.insert(event.id);
                    }
                    false
                } else {
                    true
                }
            }
            EventPhase::Update => !event.detection && self.detections.remove(&event.id),
            EventPhase::End => {
                self.detections.remove(&event.id);
                false
            }
        }
    }
}

/// The event's saved picture, waiting a little for it to be written.
pub(crate) async fn picture(state: &Arc<RwLock<AppState>>, event_id: i64) -> Option<Vec<u8>> {
    let deadline = Instant::now() + PICTURE_WAIT;
    loop {
        let (db, hub) = {
            let st = state.read().await;
            (Arc::clone(&st.db), Arc::clone(&st.events))
        };
        let _ = hub.flush_async().await;
        let thumbnail = tokio::task::spawn_blocking(move || {
            let conn = db.lock().ok()?;
            crate::events::store::get(&conn, event_id).ok()??.thumbnail
        })
        .await
        .ok()
        .flatten();
        if let Some(name) = thumbnail {
            let path = crate::snapshot::thumbnail_path(&name).ok()?;
            let size = tokio::fs::metadata(&path).await.ok()?.len();
            if size == 0 || size > MAX_PICTURE_BYTES {
                return None;
            }
            return tokio::fs::read(path).await.ok();
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    include!("redirect_tests.rs");
    use super::*;
    use nw_core::event::EventSource;
    use serde_json::json;

    /// Alert texts give the time in the recorder's time zone setting.
    #[test]
    fn alert_times_follow_the_time_zone_setting() {
        let _zone = crate::local_time::testing::change_blocking();
        // 2026-10-17 02:07:32 UTC.
        let ms = 1_792_202_852_000;
        crate::local_time::set_zone(Some("Asia/Tokyo")).unwrap();
        assert_eq!(local_time(ms), "17 Oct 11:07:32");
        let mut motion = event(EventKind::Motion, Some("cam-1"));
        motion.start_ms = ms;
        let alert = alert_for(&motion, Some("Gate"), None);
        crate::local_time::set_zone(Some("America/New_York")).unwrap();
        // The day before, in daylight saving time (UTC-4).
        assert_eq!(local_time(ms), "16 Oct 22:07:32");
        assert!(alert.message.contains(" at 17 Oct 11:07:32"), "{alert:?}");
    }

    pub(super) fn event(kind: EventKind, camera: Option<&str>) -> EventRecord {
        EventRecord {
            id: 7,
            camera_id: camera.map(str::to_owned),
            kind,
            source: EventSource::Builtin,
            start_ms: 1_000,
            end_ms: None,
            topic: None,
            score: None,
            zones: Vec::new(),
            bbox: None,
            thumbnail: None,
            detail: None,
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn config() -> AlertsConfig {
        serde_json::from_value(json!({
            "channels": [
                {"id": "desk", "name": "This computer", "kind": "desktop"},
                {"id": "phone", "name": "Phone", "kind": "ntfy", "topic": "t"},
                {"id": "off", "name": "Off", "kind": "desktop", "enabled": false}
            ],
            "rules": [
                {"id": "gate", "name": "Gate motion", "kinds": ["motion"], "cameras": ["cam-1"],
                 "channels": ["desk", "phone", "off"], "cooldown_sec": 60},
                {"id": "any", "name": "Problems", "kinds": ["camera_offline", "motion"],
                 "channels": ["phone"], "cooldown_sec": 0,
                 "schedule": [{"days": [0], "start": "08:00", "end": "09:00"}]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_detection_never_fires_a_rule() {
        let service = AlertService::default();
        let config = config();
        let mut found = event(EventKind::Motion, Some("cam-1"));
        found.detection = true;
        let sent = service.route(&config, &HashMap::new(), &found, None, Instant::now());
        assert!(sent.is_empty());
        found.detection = false;
        let sent = service.route(&config, &HashMap::new(), &found, None, Instant::now());
        assert!(!sent.is_empty(), "the same event as an alert does fire");
    }

    fn notice(phase: EventPhase, id: i64, detection: bool) -> nw_core::event::EventNotice {
        let mut found = event(EventKind::Object, Some("cam-1"));
        found.id = id;
        found.detection = detection;
        nw_core::event::EventNotice {
            seq: 1,
            phase,
            event: found,
        }
    }

    #[test]
    fn an_upgrade_fires_once_and_an_alert_start_fires_once() {
        let mut watch = DetectionWatch::default();
        // A detection stays quiet, then upgrades: one firing, never two.
        assert!(!watch.should_route(&notice(EventPhase::Start, 1, true)));
        assert!(!watch.should_route(&notice(EventPhase::Update, 1, true)));
        assert!(watch.should_route(&notice(EventPhase::Update, 1, false)));
        assert!(!watch.should_route(&notice(EventPhase::Update, 1, false)));
        // An alert fires on its start, not on its updates.
        assert!(watch.should_route(&notice(EventPhase::Start, 2, false)));
        assert!(!watch.should_route(&notice(EventPhase::Update, 2, false)));
        // A detection that ends is forgotten and never fires.
        assert!(!watch.should_route(&notice(EventPhase::Start, 3, true)));
        assert!(!watch.should_route(&notice(EventPhase::End, 3, true)));
        assert!(!watch.should_route(&notice(EventPhase::Update, 3, false)));
    }

    #[test]
    fn a_plugins_object_is_named_by_its_class() {
        let mut found = event(EventKind::Object, Some("cam-1"));
        found.detail = Some("Forklift".into());
        let alert = alert_for(&found, Some("Yard"), None);
        assert_eq!(alert.title, "Forklift detected · Yard");
        assert!(alert.message.starts_with("Forklift detected on Yard at "));
        assert!(!alert.message.ends_with(": Forklift"), "{}", alert.message);
        let unnamed = alert_for(&event(EventKind::Object, Some("cam-1")), Some("Yard"), None);
        assert_eq!(unnamed.title, "Object detected · Yard");
    }

    #[test]
    fn events_reach_each_matching_channel_once_then_the_rule_stays_quiet() {
        let service = AlertService::default();
        let names = HashMap::from([("cam-1".to_owned(), "Gate".to_owned())]);
        let now = Instant::now();
        let monday_8 = Some((0, 8 * 60 + 30));
        let routed = service.route(
            &config(),
            &names,
            &event(EventKind::Motion, Some("cam-1")),
            monday_8,
            now,
        );
        let channels: Vec<_> = routed.iter().map(|(c, _)| c.id.as_str()).collect();
        assert_eq!(
            channels,
            ["desk", "phone"],
            "disabled channels and repeats are left out"
        );
        assert_eq!(routed[0].1.title, "Motion · Gate");
        assert!(routed[0].1.message.starts_with("Motion on Gate at "));
        // Within the gate rule's quiet minute only `any` (no cooldown) fires.
        let again = service.route(
            &config(),
            &names,
            &event(EventKind::Motion, Some("cam-1")),
            monday_8,
            now,
        );
        assert_eq!(
            again.iter().map(|(c, _)| c.id.as_str()).collect::<Vec<_>>(),
            ["phone"]
        );
        let later = now + Duration::from_secs(61);
        assert_eq!(
            service
                .route(
                    &config(),
                    &names,
                    &event(EventKind::Motion, Some("cam-1")),
                    Some((0, 12 * 60)),
                    later
                )
                .len(),
            2
        );
        // Outside its hours, and without a clock, a scheduled rule stays quiet.
        assert!(service
            .route(
                &config(),
                &names,
                &event(EventKind::CameraOffline, Some("cam-2")),
                Some((1, 8 * 60 + 30)),
                later
            )
            .is_empty());
        assert!(service
            .route(
                &config(),
                &names,
                &event(EventKind::CameraOffline, Some("cam-2")),
                None,
                later
            )
            .is_empty());
    }

    fn outcomes(service: &AlertService, event_id: i64) -> Vec<(String, RuleOutcome)> {
        service
            .trace(event_id)
            .unwrap()
            .rules
            .into_iter()
            .map(|d| (d.rule_id, d.outcome))
            .collect()
    }

    #[test]
    fn a_fired_events_trace_names_the_rule_and_channels() {
        let service = AlertService::default();
        let names = HashMap::from([("cam-1".to_owned(), "Gate".to_owned())]);
        let mut motion = event(EventKind::Motion, Some("cam-1"));
        motion.score = Some(0.5);
        motion.zones = vec!["door".into()];
        motion.bbox = Some([0.1, 0.1, 0.2, 0.2]);
        let routed = service.route(
            &config(),
            &names,
            &motion,
            Some((0, 8 * 60 + 30)),
            Instant::now(),
        );
        assert_eq!(routed.len(), 2);
        let trace = service.trace(7).unwrap();
        assert!(trace.fired && !trace.retrospective);
        assert_eq!(trace.camera_id.as_deref(), Some("cam-1"));
        assert_eq!(
            (trace.score, trace.zones.clone()),
            (Some(0.5), vec!["door".to_owned()])
        );
        assert_eq!(trace.bbox, Some([0.1, 0.1, 0.2, 0.2]));
        assert_eq!(
            outcomes(&service, 7),
            [
                (
                    "gate".to_owned(),
                    RuleOutcome::Fired {
                        channels: vec!["This computer".into(), "Phone".into()],
                        joined: false
                    }
                ),
                (
                    "any".to_owned(),
                    RuleOutcome::Fired {
                        channels: vec!["Phone".into()],
                        joined: false
                    }
                ),
            ]
        );
        let (summary, _) = trace.summary(&names);
        assert_eq!(
            summary,
            "An alert was sent by “Gate motion”, “Problems” to This computer, Phone."
        );
    }

    #[test]
    fn a_quiet_events_trace_says_why_for_each_rule() {
        let service = AlertService::default();
        let names = HashMap::new();
        let now = Instant::now();
        let mut config = config();
        // Kind: tamper is in no rule.
        service.route(
            &config,
            &names,
            &event(EventKind::Tamper, Some("cam-1")),
            None,
            now,
        );
        assert_eq!(
            outcomes(&service, 7),
            [
                ("gate".to_owned(), RuleOutcome::KindMismatch),
                ("any".to_owned(), RuleOutcome::KindMismatch)
            ]
        );
        // Camera, and hours (outside them, then no clock).
        service.route(
            &config,
            &names,
            &event(EventKind::Motion, Some("cam-2")),
            Some((1, 60)),
            now,
        );
        assert_eq!(
            outcomes(&service, 7),
            [
                ("gate".to_owned(), RuleOutcome::CameraMismatch),
                ("any".to_owned(), RuleOutcome::OutsideSchedule)
            ]
        );
        service.route(
            &config,
            &names,
            &event(EventKind::Motion, Some("cam-2")),
            None,
            now,
        );
        assert_eq!(outcomes(&service, 7)[1].1, RuleOutcome::NoClock);
        // Cooldown, with what is left of it.
        let monday_8 = Some((0, 8 * 60 + 30));
        service.route(
            &config,
            &names,
            &event(EventKind::Motion, Some("cam-1")),
            monday_8,
            now,
        );
        service.route(
            &config,
            &names,
            &event(EventKind::Motion, Some("cam-1")),
            monday_8,
            now + Duration::from_millis(17_500),
        );
        assert_eq!(
            outcomes(&service, 7)[0].1,
            RuleOutcome::Cooldown { remaining_sec: 43 }
        );
        // Disabled, and no channel turned on.
        config.rules[0].enabled = false;
        config.rules[1].channels = vec!["off".into()];
        service.route(
            &config,
            &names,
            &event(EventKind::Motion, Some("cam-1")),
            monday_8,
            now + Duration::from_secs(20),
        );
        let trace = service.trace(7).unwrap();
        assert!(!trace.fired);
        assert_eq!(
            outcomes(&service, 7),
            [
                ("gate".to_owned(), RuleOutcome::Disabled),
                ("any".to_owned(), RuleOutcome::NoEnabledChannels)
            ]
        );
        // A plugin's event a rule does not choose.
        let mut found = event(EventKind::Object, Some("cam-1"));
        found.source = EventSource::Plugin;
        found.topic = Some("nw.detect".into());
        config.rules[0].plugins = vec!["nw.other".into()];
        config.rules[0].enabled = true;
        service.route(&config, &names, &found, None, now);
        assert_eq!(outcomes(&service, 7)[0].1, RuleOutcome::PluginMismatch);
        // A detection decides for the whole event.
        found.detection = true;
        service.route(&config, &names, &found, None, now);
        let trace = service.trace(7).unwrap();
        assert_eq!(trace.event_outcome, Some(EventOutcome::Detection));
        assert!(trace.rules.is_empty());
    }

    #[test]
    fn an_item_already_alerted_is_traced() {
        let service = AlertService::default();
        let (_, fired) = service.route_by(
            &config(),
            &HashMap::new(),
            &event(EventKind::Motion, Some("cam-1")),
            None,
            Instant::now(),
            |rule| {
                if rule.id == "gate" {
                    review::Turn::Skip
                } else {
                    review::Turn::Join
                }
            },
        );
        assert!(fired.is_empty(), "the other rule has hours and no clock");
        assert_eq!(outcomes(&service, 7)[0].1, RuleOutcome::AlreadySentInItem);
        let (_, fired) = service.route_by(
            &config(),
            &HashMap::new(),
            &event(EventKind::Motion, Some("cam-1")),
            None,
            Instant::now(),
            |_| review::Turn::Join,
        );
        assert_eq!(fired, ["gate"]);
        assert!(matches!(
            outcomes(&service, 7)[0].1,
            RuleOutcome::Fired { joined: true, .. }
        ));
    }

    #[test]
    fn a_snoozed_camera_sends_nothing_and_uses_up_no_cooldown() {
        let service = AlertService::default();
        let names = HashMap::new();
        let now = Instant::now();
        let mut config = config();
        let until_ms = now_ms() + 60_000;
        config
            .snoozes
            .insert("cam-1".into(), AlertSnooze { until_ms });
        let motion = event(EventKind::Motion, Some("cam-1"));
        let (routed, fired) =
            service.route_by(&config, &names, &motion, None, now, |_| review::Turn::Take);
        assert!(routed.is_empty() && fired.is_empty());
        let trace = service.trace(7).unwrap();
        assert_eq!(
            trace.event_outcome,
            Some(EventOutcome::Snoozed { until_ms })
        );
        assert_eq!(
            outcomes(&service, 7),
            [
                ("gate".to_owned(), RuleOutcome::Snoozed { until_ms }),
                ("any".to_owned(), RuleOutcome::NoClock)
            ]
        );
        // Another camera is not snoozed.
        assert!(!service
            .route(
                &config,
                &names,
                &event(EventKind::Motion, Some("cam-2")),
                Some((0, 510)),
                now
            )
            .is_empty());
        // The snooze ends: the very next event alerts, no cooldown was used.
        config.snoozes.clear();
        assert_eq!(service.route(&config, &names, &motion, None, now).len(), 2);
        // An expired snooze keeps nothing back.
        let service = AlertService::default();
        config
            .snoozes
            .insert("cam-1".into(), AlertSnooze { until_ms: 1 });
        assert_eq!(service.route(&config, &names, &motion, None, now).len(), 2);
    }

    /// An hour's snooze is about what the camera sees. Someone covering it,
    /// or it no longer recording, must still reach the user.
    #[test]
    fn a_snooze_never_hides_a_camera_that_is_covered_offline_or_not_recording() {
        let mut config = config();
        config.rules = serde_json::from_value(json!([
            {"id": "all", "name": "All", "kinds": EventKind::ALL
                .iter().map(|k| k.as_str()).collect::<Vec<_>>(), "channels": ["desk"]}
        ]))
        .unwrap();
        config.snoozes.insert(
            "cam-1".into(),
            AlertSnooze {
                until_ms: now_ms() + 60_000,
            },
        );
        for kind in EventKind::ALL {
            let sent = quieted(&config, &event(kind, Some("cam-1")), now_ms()).is_none();
            assert_eq!(sent, !kind.is_activity(), "{}", kind.as_str());
        }
    }

    #[test]
    fn an_ignored_spot_sends_nothing_and_uses_up_no_cooldown() {
        let service = AlertService::default();
        let now = Instant::now();
        let mut config = config();
        config.ignore_spots.push(
            serde_json::from_value(json!({"id": "spot-1", "camera_id": "cam-1",
                "object_kind": "motion", "box": [0.0, 0.0, 0.5, 0.5]}))
            .unwrap(),
        );
        let mut inside = event(EventKind::Motion, Some("cam-1"));
        inside.bbox = Some([0.1, 0.1, 0.1, 0.1]);
        assert!(service
            .route(&config, &HashMap::new(), &inside, None, now)
            .is_empty());
        let trace = service.trace(7).unwrap();
        assert_eq!(
            trace.event_outcome,
            Some(EventOutcome::IgnoredSpot {
                spot_id: "spot-1".into()
            })
        );
        assert_eq!(
            outcomes(&service, 7)[0].1,
            RuleOutcome::IgnoredSpot {
                spot_id: "spot-1".into()
            }
        );
        // Elsewhere in the picture, or without a box, it alerts at once.
        let mut outside = inside.clone();
        outside.bbox = Some([0.7, 0.7, 0.1, 0.1]);
        assert_eq!(
            service
                .route(&config, &HashMap::new(), &outside, None, now)
                .len(),
            2
        );
        let service = AlertService::default();
        inside.bbox = None;
        assert_eq!(
            service
                .route(&config, &HashMap::new(), &inside, None, now)
                .len(),
            2
        );
    }

    #[test]
    fn the_traces_are_bounded_and_keep_the_newest_per_event() {
        let service = AlertService::default();
        let config = config();
        let now = Instant::now();
        for id in 0..(explain::TRACES as i64 + 40) {
            let mut motion = event(EventKind::Motion, Some("cam-9"));
            motion.id = id;
            service.route(&config, &HashMap::new(), &motion, None, now);
        }
        assert_eq!(service.lock().traces.len(), explain::TRACES);
        assert!(service.trace(0).is_none(), "the oldest went");
        assert!(service.trace(explain::TRACES as i64 + 39).is_some());
        // A second decision for an event replaces the first.
        let mut again = event(EventKind::Tamper, Some("cam-9"));
        again.id = 100;
        service.route(&config, &HashMap::new(), &again, None, now);
        assert_eq!(service.lock().traces.len(), explain::TRACES);
        assert_eq!(service.trace(100).unwrap().kind, "tamper");
        assert_eq!(
            service
                .lock()
                .traces
                .iter()
                .filter(|t| t.event_id == 100)
                .count(),
            1
        );
    }

    #[test]
    fn explaining_later_uses_the_current_settings_and_no_cooldown() {
        let service = AlertService::default();
        let mut config = config();
        let motion = event(EventKind::Motion, Some("cam-1"));
        let now = Instant::now();
        let trace = explain_at(&config, &motion, now_ms(), Some((0, 8 * 60 + 30)));
        assert!(trace.retrospective && trace.fired);
        assert_eq!(
            trace.rules[0].outcome,
            RuleOutcome::WouldFire {
                channels: vec!["This computer".into(), "Phone".into()]
            }
        );
        // Explaining took no turn: the rule still fires.
        assert_eq!(
            service
                .route(&config, &HashMap::new(), &motion, None, now)
                .len(),
            2
        );
        assert!(service.trace(7).is_some_and(|t| !t.retrospective));
        // Hours at the event's start; a snooze of now says nothing about then.
        let trace = explain_at(&config, &motion, now_ms(), Some((3, 60)));
        assert_eq!(trace.rules[1].outcome, RuleOutcome::OutsideSchedule);
        let until_ms = now_ms() + 1_000;
        config
            .snoozes
            .insert("cam-1".into(), AlertSnooze { until_ms });
        let trace = explain_at(&config, &motion, now_ms(), None);
        assert_eq!(trace.event_outcome, None);
        assert!(trace.fired);
        // No rules at all.
        let trace = explain_now(&AlertsConfig::default(), &motion, now_ms());
        assert_eq!(trace.event_outcome, Some(EventOutcome::NoRules));
    }

    #[tokio::test]
    async fn a_snoozed_camera_has_no_desktop_alert_but_its_event_is_kept() {
        use crate::config::AppConfig;
        use crate::events::NewEvent;
        let path =
            std::env::temp_dir().join(format!("nw-alert-snooze-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        config.alerts = serde_json::from_value(json!({
            "channels": [{"id": "desk", "name": "Desktop", "kind": "desktop"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["desk"]}],
            "snoozes": {"cam-1": {"until_ms": now_ms() + 3_600_000}}
        }))
        .unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path,
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (hub, service, db) = {
            let st = state.read().await;
            (
                Arc::clone(&st.events),
                Arc::clone(&st.alerts),
                Arc::clone(&st.db),
            )
        };
        let (stop, stopped) = broadcast::channel(1);
        let running =
            tokio::spawn(Arc::clone(&service).run(Arc::clone(&state), Arc::clone(&hub), stopped));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let motion = hub.instant(
            NewEvent::new(Some("cam-1".into()), EventKind::Motion, EventSource::Onvif),
            5,
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while service.trace(motion.id).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(service.desktop_since(Some(0)).1.is_empty(), "snoozed");
        assert!(matches!(
            service.trace(motion.id).unwrap().event_outcome,
            Some(EventOutcome::Snoozed { .. })
        ));
        hub.flush_async().await.unwrap();
        let stored = {
            let conn = db.lock().unwrap();
            crate::events::store::get(&conn, motion.id).unwrap()
        };
        assert_eq!(
            stored.map(|e| e.kind),
            Some(EventKind::Motion),
            "still recorded"
        );
        let _ = stop.send(());
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_new_event_on_the_hub_reaches_the_desktop() {
        use crate::config::AppConfig;
        use crate::events::NewEvent;
        let path = std::env::temp_dir().join(format!("nw-alert-run-{}.json", uuid::Uuid::new_v4()));
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        config.alerts = serde_json::from_value(json!({
            "channels": [{"id": "desk", "name": "Desktop", "kind": "desktop"}],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["desk"]}]
        }))
        .unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            path,
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (hub, service) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.alerts))
        };
        let (stop, stopped) = broadcast::channel(1);
        let running =
            tokio::spawn(Arc::clone(&service).run(Arc::clone(&state), Arc::clone(&hub), stopped));
        tokio::time::sleep(Duration::from_millis(50)).await;
        hub.instant(
            NewEvent::new(Some("cam-1".into()), EventKind::Tamper, EventSource::Onvif),
            5,
        );
        hub.start(NewEvent::new(
            Some("cam-1".into()),
            EventKind::Motion,
            EventSource::Builtin,
        ));
        let mut alerts = Vec::new();
        // Motion is a camera's activity: its first alert still goes at once.
        for _ in 0..50 {
            alerts = service.desktop_since(Some(0)).1;
            if !alerts.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(alerts.len(), 1, "tamper has no rule; motion does");
        assert_eq!(alerts[0].title, "Motion · Gate");
        let _ = stop.send(());
        running.await.unwrap();
    }

    #[tokio::test]
    async fn only_clip_channels_wait_and_an_unavailable_clip_still_alerts() {
        let mut config = crate::config::AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "cam-1".into();
        // This padded range is too large for an automatic clip.
        camera.recording.event_pre_sec = 121;
        config.cameras.push(camera);
        config.alerts = serde_json::from_value(json!({
            "channels": [
                {"id": "desk", "name": "Desktop", "kind": "desktop"},
                {"id": "clip", "name": "Clip", "kind": "desktop", "attach_clip": true}
            ],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion"], "channels": ["desk", "clip"]}]
        })).unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            std::env::temp_dir().join(format!("alert-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (hub, service) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.alerts))
        };
        let (stop, stopped) = broadcast::channel(1);
        let running = tokio::spawn(Arc::clone(&service).run(state, Arc::clone(&hub), stopped));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let event = hub.start(crate::events::NewEvent::new(
            Some("cam-1".into()),
            EventKind::Motion,
            EventSource::Builtin,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            while service.history(1).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(service.desktop_since(Some(0)).1.len(), 1);
        assert_eq!(service.history(1)[0].channel_id, "desk");
        hub.end(event.id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while service.history(2).len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(service.history(1)[0].channel_id, "clip");
        assert!(service.desktop_since(Some(1)).1[0].clip_path.is_none());
        let _ = stop.send(());
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_follow_up_waits_for_its_clip_only_on_a_clip_channel() {
        let mut config = crate::config::AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://cam.invalid/1");
        camera.id = "cam-1".into();
        // This padded range is too large for an automatic clip.
        camera.recording.event_pre_sec = 121;
        config.cameras.push(camera);
        config.alerts = serde_json::from_value(json!({
            "channels": [
                {"id": "desk", "name": "Desktop", "kind": "desktop"},
                {"id": "clip", "name": "Clip", "kind": "desktop", "attach_clip": true}
            ],
            "rules": [{"id": "r", "name": "Motion", "kinds": ["motion", "line_crossing"], "channels": ["desk", "clip"]}]
        })).unwrap();
        let state = Arc::new(RwLock::new(AppState::with_database(
            config,
            std::env::temp_dir().join(format!("alert-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
            crate::db::connection::open_in_memory().unwrap(),
        )));
        let (hub, service) = {
            let st = state.read().await;
            (Arc::clone(&st.events), Arc::clone(&st.alerts))
        };
        let (stop, stopped) = broadcast::channel(1);
        let running = tokio::spawn(Arc::clone(&service).run(state, Arc::clone(&hub), stopped));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut started = Vec::new();
        for kind in [EventKind::Motion, EventKind::LineCrossing] {
            started.push(hub.start(crate::events::NewEvent::new(
                Some("cam-1".into()),
                kind,
                EventSource::Builtin,
            )));
        }
        let reach = |count: usize| {
            let service = Arc::clone(&service);
            tokio::time::timeout(Duration::from_secs(8), async move {
                while service.history(10).len() < count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        // The first alert at once, then one follow-up; the clip channel waits.
        reach(2).await.unwrap();
        assert!(service.history(10).iter().all(|d| d.channel_id == "desk"));
        for event in started {
            hub.end(event.id).unwrap();
        }
        reach(4).await.unwrap();
        let sent = service.history(10);
        assert_eq!(sent.iter().filter(|d| d.channel_id == "clip").count(), 2);
        assert_eq!(sent.len(), 4);
        let _ = stop.send(());
        running.await.unwrap();
    }

    /// A switch that fails takes its cameras down together: one alert a
    /// channel, not one a camera (2026-12-15: past 20 a minute the rest were
    /// skipped).
    #[test]
    fn cameras_that_go_offline_together_send_one_alert() {
        let channel = |id: &str| config().channels.into_iter().find(|c| c.id == id).unwrap();
        let offline = |n: usize, kind: EventKind| {
            let id = format!("cam-{n}");
            alert_for(&event(kind, Some(&id)), Some(&format!("Camera {n}")), None)
        };
        let now = Instant::now();
        let mut grouped = Grouped::default();
        for n in 1..=48 {
            let alert = offline(n, EventKind::CameraOffline);
            assert!(is_shared_problem(&alert.event));
            grouped.add(
                channel("phone"),
                alert,
                now + Duration::from_millis(n as u64),
            );
        }
        let silent = now + crate::pipeline::supervisor::NO_FRAME_TIMEOUT;
        assert!(grouped.due.unwrap() > silent + Duration::from_secs(5));
        grouped.add(
            channel("phone"),
            offline(3, EventKind::CameraOffline),
            silent,
        );
        assert_eq!(grouped.due, Some(silent + GROUP_WAIT));
        grouped.add(channel("desk"), offline(1, EventKind::CameraOffline), now);
        grouped.add(
            channel("phone"),
            offline(9, EventKind::RecordingFailed),
            now + GROUP_WAIT_MAX - Duration::from_secs(1),
        );
        assert_eq!(
            grouped.due,
            Some(now + Duration::from_millis(1) + GROUP_WAIT_MAX),
            "cameras that keep following never put it off for ever"
        );
        let sent = grouped.take();
        assert_eq!(sent.len(), 3);
        let all = &sent[0].1;
        assert_eq!(all.title, "Camera offline · 48 cameras");
        assert!(
            all.message.contains(": Camera 1, Camera 2, "),
            "{}",
            all.message
        );
        assert!(
            all.message.ends_with("Camera 20 and 28 more"),
            "{}",
            all.message
        );
        assert_eq!((all.cameras.len(), &all.event.camera_id), (48, &None));
        // One camera alone reads as it always did.
        assert_eq!(sent[1].1.title, "Camera offline · Camera 1");
        assert_eq!(sent[1].1.event.camera_id.as_deref(), Some("cam-1"));
        assert_eq!(sent[2].1.title, "Recording failed · Camera 9");
        // Someone who may see only some of the cameras hears of those only.
        let service = AlertService::default();
        service.push_desktop(all);
        let shown = json!(service.desktop_since(Some(0)).1.remove(0));
        assert_eq!(seen_by(shown.clone(), |_| true), Some(shown.clone()));
        assert_eq!(seen_by(shown.clone(), |id| id == "other"), None);
        let two = seen_by(shown.clone(), |id| ["cam-2", "cam-30"].contains(&id)).unwrap();
        assert_eq!(two["title"], "Camera offline · 2 cameras");
        let text = two.to_string();
        assert!(text.contains(": Camera 2, Camera 30\""), "{text}");
        assert!(!text.contains("Camera 1,"), "{text}");
        assert_eq!(two["cameras"].as_array().map(Vec::len), Some(2));
        let one = seen_by(shown, |id| id == "cam-30").unwrap();
        assert_eq!(one["title"], "Camera offline · Camera 30");
        let drive = json!({"title": "Recording drive almost full", "camera_id": null});
        assert_eq!(seen_by(drive.clone(), |_| false), Some(drive));
        assert!(grouped.due.is_none() && grouped.take().is_empty());
        assert!(!is_shared_problem(&event(EventKind::Motion, Some("cam-1"))));
    }

    #[test]
    fn desktop_alerts_are_numbered_and_a_headless_recorder_keeps_none() {
        let service = AlertService::default();
        let alert = alert_for(
            &event(EventKind::Motion, Some("cam-1")),
            Some("Gate"),
            Some("Gate motion"),
        );
        let desk = config().channels[0].clone();
        assert_eq!(service.desktop_since(None), (0, vec![]));
        service.dispatch(desk.clone(), alert.clone(), false);
        let (seq, alerts) = service.desktop_since(Some(0));
        assert_eq!((seq, alerts.len()), (1, 1));
        assert_eq!(alerts[0].title, "Motion · Gate");
        assert!(service.desktop_since(Some(1)).1.is_empty());
        service.dispatch(desk, alert, true);
        assert_eq!(service.desktop_since(None).0, 1);
        let history = service.history(10);
        assert!(
            !history[0].ok
                && history[0]
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("without a desktop")
        );
        assert!(history[1].ok);
    }

    #[test]
    fn desktop_clip_links_follow_the_camera_access_filter() {
        let service = AlertService::default();
        let mut alert = alert_for(&event(EventKind::Motion, Some("cam-1")), Some("Gate"), None);
        alert.clip_path = Some("event.mp4".into());
        service.push_desktop(&alert);
        let entry = json!(service.desktop_since(Some(0)).1.remove(0));
        assert_eq!(entry["clip_path"], "event.mp4");
        assert!(entry["message"].as_str().unwrap().contains("Click to open"));
        assert!(seen_by(entry.clone(), |id| id == "cam-1").is_some());
        assert!(seen_by(entry, |_| false).is_none());
    }

    #[test]
    fn a_channel_sends_at_most_its_rate_a_minute() {
        let service = AlertService::default();
        let now = Instant::now();
        for _ in 0..CHANNEL_RATE {
            assert!(service.within_rate("phone", now));
        }
        assert!(!service.within_rate("phone", now));
        assert!(service.within_rate("other", now));
        assert!(service.within_rate("phone", now + Duration::from_secs(60)));
    }

    /// The daily recording proof's digest: every channel at once, each
    /// listed; this computer's desktop when there is no channel.
    #[tokio::test]
    async fn a_notice_goes_to_every_channel_and_is_listed() {
        let service = AlertService::default();
        let channels: Vec<AlertChannel> = serde_json::from_value(json!([
            {"id": "desk", "name": "Desk", "kind": "desktop"},
            {"id": "hook", "name": "Hook", "kind": "webhook", "url": "http://127.0.0.1:9/hook"}
        ]))
        .unwrap();
        let sent = service
            .send_notice(
                &channels,
                "Recording proof · Site",
                "All 2 cameras recorded fully yesterday.",
                false,
                false,
            )
            .await;
        assert_eq!(sent.len(), 2);
        assert!(sent[0].ok && sent[0].channel_id == "desk");
        assert!(!sent[1].ok && sent[1].channel_id == "hook");
        assert!(sent
            .iter()
            .all(|d| d.rule.as_deref() == Some(NOTICE_RULE) && !d.test));
        let (_, shown) = service.desktop_since(Some(0));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].message, "All 2 cameras recorded fully yesterday.");
        let listed = serde_json::to_value(&shown[0]).unwrap();
        assert!(
            seen_by(listed, |_| true).is_none(),
            "it names every camera: not for a user limited to some"
        );
        assert_eq!(service.history(10).len(), 2);
        // No channel: the desktop, when there is one.
        let alone = service.send_notice(&[], "T", "M", false, true).await;
        assert_eq!(alone.len(), 1);
        assert!(alone[0].ok && alone[0].test && alone[0].kind == "desktop");
        assert!(service
            .send_notice(&[], "T", "M", true, false)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_failing_channel_is_reported_without_its_secret() {
        let service = AlertService::default();
        let channel: AlertChannel = serde_json::from_value(json!({
            "id": "bot", "name": "Chat", "kind": "webhook",
            "url": "http://127.0.0.1:9/hook", "secret": "s3cret"
        }))
        .unwrap();
        let result = service.test(&channel, "Site", false).await;
        let error = result.unwrap_err();
        assert!(
            !error.contains("s3cret") && !error.contains("127.0.0.1"),
            "{error}"
        );
        let history = service.history(1);
        assert!(history[0].test && !history[0].ok);
    }

    #[tokio::test]
    async fn a_webhook_receives_the_alert_as_json_with_its_token() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let n = socket.read(&mut buffer).await.unwrap();
                received.extend_from_slice(&buffer[..n]);
                let text = String::from_utf8_lossy(&received);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
            }
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&received).into_owned()
        });
        let channel: AlertChannel = serde_json::from_value(json!({
            "id": "hook", "name": "Hook", "kind": "webhook",
            "url": format!("http://127.0.0.1:{port}/hook"), "secret": "tok"
        }))
        .unwrap();
        let alert = alert_for(
            &event(EventKind::Motion, Some("cam-1")),
            Some("Gate"),
            Some("Gate motion"),
        );
        deliver::deliver_with_clip(
            AlertService::default().client.as_ref().unwrap(),
            &channel.target,
            &alert,
            None,
        )
        .await
        .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /hook "));
        assert!(request
            .to_ascii_lowercase()
            .contains("x-neurowatch-token: tok"));
        let body: serde_json::Value =
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["event"]["kind"], "motion");
        assert_eq!(body["event"]["camera_name"], "Gate");
        assert_eq!(body["rule"], "Gate motion");
        assert!(body.get("events").is_none(), "one event: no list of them");
    }
}
