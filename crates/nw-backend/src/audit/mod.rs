//! Audit log: who did what on this recorder.
//!
//! Sign-ins, account changes, settings and camera changes, clip exports and
//! event deletes are written to the `audit_log` table of the recorder
//! database (schema v13, `crate::db::schema`). Entries are appended only:
//! nothing edits or deletes one, except retention pruning of the oldest
//! ([`prune_old`]). Admins read them with `audit.list` and export them as
//! CSV with `audit.export` (`crate::ipc::audit_handler`).
//!
//! Every write goes through [`AuditLog::record`], which hands the entry to
//! its own thread: an action never waits for, or fails because of, the
//! audit log.

pub mod csv;
pub mod diff;
pub mod hook;
pub mod redact;
pub mod store;

use std::net::SocketAddr;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::accounts::Session;

/// Entries waiting for the writer; more are dropped (and logged) rather
/// than slowing the action down.
const QUEUE: usize = 1024;
/// Longest [`AuditLog::flush`] waits.
const FLUSH_WAIT: Duration = Duration::from_secs(5);

enum Msg {
    Entry(NewEntry),
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Appends entries on its own thread; never blocks or fails the caller.
pub struct AuditLog {
    tx: SyncSender<Msg>,
}

impl AuditLog {
    /// Start the writer thread over the recorder database.
    pub fn new(db: Arc<Mutex<rusqlite::Connection>>) -> Self {
        Self::with_queue(db, QUEUE)
    }

    fn with_queue(db: Arc<Mutex<rusqlite::Connection>>, queue: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel(queue);
        let spawned = std::thread::Builder::new()
            .name("nw-audit-db".into())
            .spawn(move || write_loop(&db, &rx));
        if let Err(error) = spawned {
            tracing::error!(%error, "Audit log writer did not start; actions are not audited");
        }
        Self { tx }
    }

    /// Append `entry` (its target and details kept short and free of
    /// control characters). A full queue or a stopped writer drops it with
    /// a warning: the action it records goes on regardless.
    pub fn record(&self, mut entry: NewEntry) {
        entry.actor = redact::clip(&redact::scrub_text(&entry.actor), redact::MAX_VALUE_CHARS);
        entry.target = redact::clip(&redact::scrub_text(&entry.target), redact::MAX_VALUE_CHARS);
        entry.details = redact::limit_details(entry.details);
        let action = entry.action.code();
        match self.tx.try_send(Msg::Entry(entry)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                tracing::warn!(action, "Audit entry not recorded: the writer is behind");
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::warn!(action, "Audit entry not recorded: the writer stopped");
            }
        }
    }

    /// Wait (at most a few seconds) until everything recorded so far is
    /// stored: before reads, at shutdown and in tests.
    pub async fn flush(&self) {
        let (done, finished) = tokio::sync::oneshot::channel();
        let tx = self.tx.clone();
        // A full queue makes `send` wait: off the async workers.
        let sent = tokio::task::spawn_blocking(move || tx.send(Msg::Flush(done)).is_ok()).await;
        if matches!(sent, Ok(true)) {
            let _ = tokio::time::timeout(FLUSH_WAIT, finished).await;
        }
    }
}

/// Remove entries past the configured retention, and the oldest beyond
/// [`MAX_ENTRIES`]. Runs at startup and every 10 minutes (`crate::runtime`);
/// pruning itself is not audited.
pub async fn prune_old(state: &Arc<tokio::sync::RwLock<crate::app_state::AppState>>) {
    let (db, days) = {
        let st = state.read().await;
        (Arc::clone(&st.db), st.config.audit.retention_days)
    };
    let before = crate::events::now_ms() - i64::from(days) * 24 * 60 * 60 * 1000;
    let pruned = tokio::task::spawn_blocking(move || {
        let conn = db.lock().ok()?;
        store::prune(&conn, before, MAX_ENTRIES)
            .map_err(|error| tracing::warn!(%error, "Could not prune the audit log"))
            .ok()
    })
    .await
    .ok()
    .flatten();
    if let Some(removed) = pruned.filter(|removed| *removed > 0) {
        tracing::info!(removed, days, "Old audit log entries removed");
    }
}

fn write_loop(db: &Arc<Mutex<rusqlite::Connection>>, rx: &mpsc::Receiver<Msg>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Entry(entry) => {
                let conn = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Err(error) = store::insert(&conn, &entry) {
                    tracing::warn!(%error, action = entry.action.code(), "Could not write the audit log");
                }
            }
            Msg::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Entries older than this many days are pruned, unless configured otherwise.
pub const DEFAULT_RETENTION_DAYS: u32 = 90;
/// The longest retention a user may choose.
pub const MAX_RETENTION_DAYS: u32 = 3650;
/// At most this many entries are kept; the oldest go first.
pub const MAX_ENTRIES: i64 = 100_000;
/// What a secret is replaced with in an entry.
pub const REDACTED: &str = "[redacted]";

/// Every action the audit log records. New actions (for example two-step
/// sign-in codes) are added here and nowhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SignInOk,
    SignInFailed,
    SignOut,
    PasswordChanged,
    UserCreated,
    UserChanged,
    UserDeleted,
    SignInRequirementChanged,
    SettingChanged,
    CameraAdded,
    CameraChanged,
    CameraRemoved,
    RecordingExported,
    EventDeleted,
    /// Older data was removed to free disk space (`disk_use`).
    DiskSpaceFreed,
    AuditExported,
    /// A browser or phone was approved for web-portal requests.
    DeviceAdded,
    /// Approved devices were removed.
    DeviceRevoked,
    DeviceRoleChanged,
    /// A local admin started a new, empty device list.
    DeviceListReset,
    /// The stored device list is older than the last one this recorder
    /// wrote (restored from a backup, or changed outside it).
    DeviceListRolledBack,
    /// What a limited assistant device may do was changed.
    DevicePolicyChanged,
    /// A limited assistant device's approval was extended.
    DeviceRenewed,
    /// A request from a limited assistant device (`mcp:<device id>`),
    /// answered or refused.
    AssistantRequest,
    /// Directory sign-in settings were changed (never the password).
    DirectorySettingsChanged,
    /// A directory user's sessions were ended by a re-check.
    DirectorySessionRevoked,
    /// Single sign-on settings were changed (never the client secret).
    OidcSettingsChanged,
    /// A single sign-on user's sessions were ended by a re-check.
    OidcSessionRevoked,
    /// SAML single sign-on settings were changed (with what changed).
    SamlSettingsChanged,
    /// A SAML user's session ended (the IdP's session end, the longest
    /// session, or the settings changed).
    SamlSessionEnded,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Self::SignInOk,
        Self::SignInFailed,
        Self::SignOut,
        Self::PasswordChanged,
        Self::UserCreated,
        Self::UserChanged,
        Self::UserDeleted,
        Self::SignInRequirementChanged,
        Self::SettingChanged,
        Self::CameraAdded,
        Self::CameraChanged,
        Self::CameraRemoved,
        Self::RecordingExported,
        Self::EventDeleted,
        Self::DiskSpaceFreed,
        Self::AuditExported,
        Self::DeviceAdded,
        Self::DeviceRevoked,
        Self::DeviceRoleChanged,
        Self::DeviceListReset,
        Self::DeviceListRolledBack,
        Self::DevicePolicyChanged,
        Self::DeviceRenewed,
        Self::AssistantRequest,
        Self::DirectorySettingsChanged,
        Self::DirectorySessionRevoked,
        Self::OidcSettingsChanged,
        Self::OidcSessionRevoked,
        Self::SamlSettingsChanged,
        Self::SamlSessionEnded,
    ];

    /// The stable code stored and shown for this action.
    pub fn code(self) -> &'static str {
        match self {
            Self::SignInOk => "sign_in_ok",
            Self::SignInFailed => "sign_in_failed",
            Self::SignOut => "sign_out",
            Self::PasswordChanged => "password_changed",
            Self::UserCreated => "user_created",
            Self::UserChanged => "user_changed",
            Self::UserDeleted => "user_deleted",
            Self::SignInRequirementChanged => "sign_in_requirement_changed",
            Self::SettingChanged => "setting_changed",
            Self::CameraAdded => "camera_added",
            Self::CameraChanged => "camera_changed",
            Self::CameraRemoved => "camera_removed",
            Self::RecordingExported => "recording_exported",
            Self::EventDeleted => "event_deleted",
            Self::DiskSpaceFreed => "disk_space_freed",
            Self::AuditExported => "audit_exported",
            Self::DeviceAdded => "device_added",
            Self::DeviceRevoked => "device_revoked",
            Self::DeviceRoleChanged => "device_role_changed",
            Self::DeviceListReset => "device_list_reset",
            Self::DeviceListRolledBack => "device_list_rolled_back",
            Self::DevicePolicyChanged => "device_policy_changed",
            Self::DeviceRenewed => "device_renewed",
            Self::AssistantRequest => "assistant_request",
            Self::DirectorySettingsChanged => "directory_settings_changed",
            Self::DirectorySessionRevoked => "directory_session_revoked",
            Self::OidcSettingsChanged => "oidc_settings_changed",
            Self::OidcSessionRevoked => "oidc_session_revoked",
            Self::SamlSettingsChanged => "saml_settings_changed",
            Self::SamlSessionEnded => "saml_session_ended",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.code() == code)
    }
}

/// Who made a request, and from where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    /// A user name; `system` (the recorder itself), `portal` (the web
    /// portal), `portal:<user id>` (a web portal user the portal names) or
    /// `unknown` (sign-in is off, so nobody is named).
    pub actor: String,
    /// The peer's IP address for TCP connections from another computer;
    /// `cloud` for the web portal; `cloud` or `local` for an assistant;
    /// empty when local or unknown.
    pub source: String,
    /// A limited assistant's label, written into each entry's details as
    /// `assistant` (see [`Caller::mcp`]).
    pub label: Option<String>,
}

impl Caller {
    pub fn system() -> Self {
        Self {
            actor: "system".into(),
            source: String::new(),
            label: None,
        }
    }

    pub fn portal() -> Self {
        Self {
            actor: "portal".into(),
            source: "cloud".into(),
            label: None,
        }
    }

    /// A web portal user the portal names (by its portal user id), as
    /// `portal:<id>`.
    pub fn portal_user(id: &str) -> Self {
        Self {
            actor: format!("portal:{id}"),
            source: "cloud".into(),
            label: None,
        }
    }

    /// A request from an approved device of the web portal: the user the
    /// recorder's own device list names (`portal:<user id>`), from the
    /// device (`cloud:<device id>`).
    pub fn portal_device(user_id: &str, device_id: &str) -> Self {
        Self {
            actor: format!("portal:{user_id}"),
            source: format!("cloud:{device_id}"),
            label: None,
        }
    }

    /// A limited assistant device (`kind: "mcp"`): `mcp:<device id>`,
    /// from `source` (`cloud` through NeuroWatch Cloud, `local` over the
    /// local connection), its `label` kept in each entry's details.
    pub fn mcp(device_id: &str, label: &str, source: &str) -> Self {
        Self {
            actor: format!("mcp:{device_id}"),
            source: source.to_owned(),
            label: Some(label.to_owned()),
        }
    }

    /// A desktop or TCP caller: the signed-in user, or `unknown`.
    pub fn ipc(session: Option<&Session>, peer: Option<SocketAddr>) -> Self {
        Self {
            actor: session.map_or_else(|| "unknown".to_owned(), |s| s.username.clone()),
            source: source_of(peer),
            label: None,
        }
    }
}

/// A peer's address as an entry's source: its IP without the port, or empty
/// for none and for this computer (loopback, also as an IPv4-mapped IPv6
/// address: Windows clients connect to `127.0.0.1`).
pub fn source_of(peer: Option<SocketAddr>) -> String {
    match peer.map(|peer| peer.ip().to_canonical()) {
        Some(ip) if !ip.is_loopback() => ip.to_string(),
        _ => String::new(),
    }
}

/// An entry before it is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct NewEntry {
    /// Unix time in milliseconds (UTC).
    pub at_ms: i64,
    pub actor: String,
    pub source: String,
    pub action: Action,
    pub target: String,
    pub details: Value,
    pub ok: bool,
}

impl NewEntry {
    /// An entry made now by `caller`.
    pub fn new(
        caller: &Caller,
        action: Action,
        target: impl Into<String>,
        details: Value,
        ok: bool,
    ) -> Self {
        let details = match &caller.label {
            None => details,
            Some(label) => with_assistant(details, label),
        };
        Self {
            at_ms: crate::events::now_ms(),
            actor: caller.actor.clone(),
            source: caller.source.clone(),
            action,
            target: target.into(),
            details,
            ok,
        }
    }
}

/// `details` with the assistant's `label` added (an object; nothing else
/// is wrapped, so its shape stays as written).
fn with_assistant(details: Value, label: &str) -> Value {
    match details {
        Value::Null => serde_json::json!({ "assistant": label }),
        Value::Object(mut map) => {
            map.insert("assistant".into(), Value::String(label.to_owned()));
            Value::Object(map)
        }
        other => other,
    }
}

/// A stored entry, as `audit.list` returns it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditRecord {
    pub id: i64,
    /// Unix time in milliseconds (UTC).
    pub ts_ms: i64,
    pub actor: String,
    pub source: String,
    /// An [`Action`] code; a code from a newer version is kept as it is.
    pub action: String,
    pub target: String,
    /// Short JSON text.
    pub details: String,
    /// `ok` or `failed`.
    pub result: &'static str,
}

fn default_retention() -> u32 {
    DEFAULT_RETENTION_DAYS
}

/// The `audit` section of the configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditConfig {
    /// Entries older than this many days are pruned (1 to 3650).
    #[serde(default = "default_retention")]
    pub retention_days: u32,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl AuditConfig {
    /// `current` with the fields of `changes` applied (a `config.set`
    /// `audit` object), or why they cannot be.
    pub fn changed(current: &Self, changes: &Value) -> anyhow::Result<Self> {
        let mut next = current.clone();
        if let Some(value) = changes.get("retention_days") {
            next.retention_days = value
                .as_u64()
                .filter(|days| (1..=u64::from(MAX_RETENTION_DAYS)).contains(days))
                .and_then(|days| u32::try_from(days).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("the audit log must be kept 1 to {MAX_RETENTION_DAYS} days")
                })?;
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_action_has_a_stable_snake_case_code() {
        let codes: Vec<&str> = Action::ALL.iter().map(|a| a.code()).collect();
        assert_eq!(
            codes,
            [
                "sign_in_ok",
                "sign_in_failed",
                "sign_out",
                "password_changed",
                "user_created",
                "user_changed",
                "user_deleted",
                "sign_in_requirement_changed",
                "setting_changed",
                "camera_added",
                "camera_changed",
                "camera_removed",
                "recording_exported",
                "event_deleted",
                "disk_space_freed",
                "audit_exported",
                "device_added",
                "device_revoked",
                "device_role_changed",
                "device_list_reset",
                "device_list_rolled_back",
                "device_policy_changed",
                "device_renewed",
                "assistant_request",
                "directory_settings_changed",
                "directory_session_revoked",
                "oidc_settings_changed",
                "oidc_session_revoked",
                "saml_settings_changed",
                "saml_session_ended",
            ]
        );
        for action in Action::ALL {
            assert_eq!(Action::parse(action.code()), Some(*action));
            // The serde name is the same code.
            assert_eq!(json!(action), json!(action.code()));
        }
        assert_eq!(Action::parse("totally_new"), None);
    }

    fn database() -> Arc<Mutex<rusqlite::Connection>> {
        Arc::new(Mutex::new(crate::db::connection::open_in_memory().unwrap()))
    }

    fn rows(db: &Arc<Mutex<rusqlite::Connection>>) -> Vec<AuditRecord> {
        let conn = db.lock().unwrap();
        store::list(
            &conn,
            &store::Filter {
                limit: 10_000,
                ..store::Filter::default()
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn entries_are_written_on_their_own_thread_kept_short_and_flushed() {
        let db = database();
        let log = AuditLog::new(Arc::clone(&db));
        let caller = Caller::ipc(None, Some("192.0.2.10:5000".parse().unwrap()));
        log.record(NewEntry::new(
            &caller,
            Action::CameraRemoved,
            format!("Gate\n{}", "x".repeat(500)),
            json!({"camera_id": "cam-1"}),
            true,
        ));
        log.flush().await;
        let stored = rows(&db);
        assert_eq!(stored.len(), 1);
        let entry = &stored[0];
        assert_eq!(
            (entry.actor.as_str(), entry.source.as_str()),
            ("unknown", "192.0.2.10")
        );
        assert_eq!(entry.action, "camera_removed");
        assert!(!entry.target.contains('\n'));
        assert_eq!(entry.target.chars().count(), redact::MAX_VALUE_CHARS);
        assert_eq!(entry.details, r#"{"camera_id":"cam-1"}"#);
        assert_eq!(entry.result, "ok");
    }

    #[tokio::test]
    async fn a_full_queue_drops_entries_without_blocking() {
        let db = database();
        let log = AuditLog::with_queue(Arc::clone(&db), 1);
        let entry = || {
            NewEntry::new(
                &Caller::system(),
                Action::SettingChanged,
                "k",
                json!({}),
                true,
            )
        };
        let started = std::time::Instant::now();
        {
            // The database is busy: the writer waits, the queue fills.
            let _busy = db.lock().unwrap();
            for _ in 0..100 {
                log.record(entry());
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "recording never waits: {:?}",
            started.elapsed()
        );
        log.flush().await;
        let stored = rows(&db).len();
        assert!((1..=2).contains(&stored), "{stored} entries stored");
    }

    #[tokio::test]
    async fn a_broken_table_is_logged_and_never_stops_the_writer() {
        let db = database();
        let log = AuditLog::new(Arc::clone(&db));
        db.lock()
            .unwrap()
            .execute_batch("ALTER TABLE audit_log RENAME TO audit_log_away;")
            .unwrap();
        log.record(NewEntry::new(
            &Caller::system(),
            Action::SignOut,
            "a",
            json!({}),
            true,
        ));
        log.flush().await;
        db.lock()
            .unwrap()
            .execute_batch("ALTER TABLE audit_log_away RENAME TO audit_log;")
            .unwrap();
        log.record(NewEntry::new(
            &Caller::system(),
            Action::SignOut,
            "b",
            json!({}),
            true,
        ));
        log.flush().await;
        let targets: Vec<String> = rows(&db).into_iter().map(|r| r.target).collect();
        assert_eq!(targets, ["b"]);
    }

    #[tokio::test]
    async fn old_entries_are_pruned_by_the_configured_retention() {
        let mut config = crate::config::AppConfig::default();
        config.audit.retention_days = 10;
        let state = Arc::new(tokio::sync::RwLock::new(crate::app_state::AppState::new(
            config,
            std::env::temp_dir().join(format!("nw-audit-prune-{}.json", uuid::Uuid::new_v4())),
            crate::pipeline::hwaccel::HwAccelKind::Software,
        )));
        let (log, db) = {
            let st = state.read().await;
            (Arc::clone(&st.audit), Arc::clone(&st.db))
        };
        let day = 24 * 60 * 60 * 1000;
        let now = crate::events::now_ms();
        for (age_days, target) in [(11, "old"), (9, "recent"), (0, "today")] {
            let mut entry =
                NewEntry::new(&Caller::system(), Action::SignOut, target, json!({}), true);
            entry.at_ms = now - age_days * day;
            log.record(entry);
        }
        log.flush().await;
        prune_old(&state).await;
        let kept: Vec<String> = rows(&db).into_iter().map(|r| r.target).collect();
        assert_eq!(kept, ["today", "recent"]);
        state.write().await.stop_all();
    }

    #[test]
    fn retention_days_default_to_90_and_are_checked() {
        let config: AuditConfig = serde_json::from_value(json!({})).unwrap();
        assert_eq!(config.retention_days, 90);
        assert_eq!(AuditConfig::default().retention_days, 90);
        let changed = AuditConfig::changed(&config, &json!({"retention_days": 30})).unwrap();
        assert_eq!(changed.retention_days, 30);
        assert_eq!(
            AuditConfig::changed(&config, &json!({})).unwrap(),
            config,
            "nothing asked, nothing changed"
        );
        for bad in [json!(0), json!(3651), json!(-1), json!("90"), json!(1.5)] {
            let error = AuditConfig::changed(&config, &json!({"retention_days": bad}))
                .unwrap_err()
                .to_string();
            assert_eq!(error, "the audit log must be kept 1 to 3650 days");
        }
        assert!(AuditConfig::changed(&config, &json!({"retention_days": 3650})).is_ok());
    }

    #[test]
    fn the_source_is_the_peer_ip_only_for_other_computers() {
        let at = |text: &str| Some(text.parse::<SocketAddr>().unwrap());
        assert_eq!(source_of(at("192.0.2.10:5000")), "192.0.2.10");
        assert_eq!(source_of(at("[2001:db8::7]:5000")), "2001:db8::7");
        assert_eq!(source_of(at("[::ffff:192.0.2.10]:5000")), "192.0.2.10");
        assert_eq!(source_of(at("127.0.0.1:7676")), "");
        assert_eq!(source_of(at("[::1]:7676")), "");
        assert_eq!(source_of(at("[::ffff:127.0.0.1]:7676")), "");
        assert_eq!(source_of(None), "");
    }

    #[test]
    fn callers_are_named_by_session_or_as_unknown_system_or_portal() {
        let session = Session {
            username: "ann".into(),
            role: crate::accounts::Role::Admin,
            cameras: vec![],
        };
        let peer = Some("192.0.2.10:5000".parse().unwrap());
        assert_eq!(
            Caller::ipc(Some(&session), peer),
            Caller {
                actor: "ann".into(),
                source: "192.0.2.10".into(),
                label: None,
            }
        );
        assert_eq!(Caller::ipc(None, None).actor, "unknown");
        assert_eq!(
            (Caller::system().actor, Caller::system().source),
            ("system".into(), String::new())
        );
        assert_eq!(
            (Caller::portal().actor, Caller::portal().source),
            ("portal".into(), "cloud".into())
        );
        let user = Caller::portal_user("2b9e4c1a-6f0d-4a52-9d3e-7c1b0a8f5e21");
        assert_eq!(
            (user.actor.as_str(), user.source.as_str()),
            ("portal:2b9e4c1a-6f0d-4a52-9d3e-7c1b0a8f5e21", "cloud")
        );
        let device = Caller::portal_device("user-7", "4XKQ1T9V2M8R6Y0B3C5D7F9G1H");
        assert_eq!(
            (device.actor.as_str(), device.source.as_str()),
            ("portal:user-7", "cloud:4XKQ1T9V2M8R6Y0B3C5D7F9G1H")
        );
        let assistant = Caller::mcp("6M0QK7X3V9T2R8Y4B1C5D7F9G0", "Kitchen helper", "local");
        assert_eq!(
            (assistant.actor.as_str(), assistant.source.as_str()),
            ("mcp:6M0QK7X3V9T2R8Y4B1C5D7F9G0", "local")
        );
        // The label rides in every entry's details, whatever they hold.
        let entry = NewEntry::new(&assistant, Action::CameraRemoved, "cam", Value::Null, true);
        assert_eq!(entry.details, json!({"assistant": "Kitchen helper"}));
        let entry = NewEntry::new(
            &assistant,
            Action::CameraChanged,
            "cam",
            json!({"fields": {"name": "Gate"}}),
            true,
        );
        assert_eq!(entry.details["assistant"], "Kitchen helper");
        assert_eq!(entry.details["fields"]["name"], "Gate");
        assert_eq!(Caller::portal().label, None);
    }
}
