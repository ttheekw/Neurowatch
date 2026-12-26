//! IPC handler for `audit.*` methods: reading the audit log ([`crate::audit`]).
//!
//! Methods (admins only: they are in none of `accounts::access`'s lists):
//!   audit.list:    {from_ms?, to_ms?, actor?, action?, text?, before_id?, limit?}
//!                  → {entries: [AuditRecord] (newest first), actions: [code],
//!                     retention_days, max_entries}
//!   audit.export:  the same filters, without paging → {csv, rows}; recorded
//!                  as `audit_exported`
//!
//! There is no method that edits or deletes an entry.

use std::sync::Arc;

use nw_core::ipc::RpcError;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::app_state::AppState;
use crate::audit::{self, store::Filter, Action, AuditRecord, Caller, NewEntry};

/// Entries `audit.list` returns when no limit is asked for, and at most.
const DEFAULT_LIMIT: u32 = 200;
const MAX_LIMIT: u32 = 1000;
/// Longest search text and user name accepted.
const MAX_TEXT: usize = 200;

pub struct AuditHandler {
    state: Arc<RwLock<AppState>>,
}

fn optional_i64(params: &Value, key: &str) -> Result<Option<i64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("'{key}' must be a number"))),
    }
}

fn optional_text(params: &Value, key: &str) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.chars().count() <= MAX_TEXT => {
            let text = text.trim();
            Ok((!text.is_empty()).then(|| text.to_owned()))
        }
        Some(_) => Err(RpcError::invalid_params(format!(
            "'{key}' must be a text of at most {MAX_TEXT} characters"
        ))),
    }
}

/// The filters of a request (`limit` and `before_id` only when `paged`).
fn filter(params: &Value, paged: bool) -> Result<Filter, RpcError> {
    let action = optional_text(params, "action")?;
    if let Some(code) = &action {
        if Action::parse(code).is_none() {
            return Err(RpcError::invalid_params(format!("Unknown action '{code}'")));
        }
    }
    let limit = if paged {
        match optional_i64(params, "limit")? {
            None => DEFAULT_LIMIT,
            Some(limit) => u32::try_from(limit.clamp(1, i64::from(MAX_LIMIT))).unwrap_or(MAX_LIMIT),
        }
    } else {
        u32::try_from(audit::MAX_ENTRIES).unwrap_or(u32::MAX)
    };
    Ok(Filter {
        from_ms: optional_i64(params, "from_ms")?,
        to_ms: optional_i64(params, "to_ms")?,
        actor: optional_text(params, "actor")?,
        action,
        text: optional_text(params, "text")?,
        before_id: if paged {
            optional_i64(params, "before_id")?
        } else {
            None
        },
        limit,
    })
}

impl AuditHandler {
    pub fn new(state: Arc<RwLock<AppState>>) -> Self {
        Self { state }
    }

    pub async fn dispatch(
        &self,
        method: &str,
        params: &Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        match method {
            "audit.list" => {
                let entries = self.read(filter(params, true)?).await?;
                let retention_days = self.state.read().await.config.audit.retention_days;
                let actions: Vec<&str> = Action::ALL.iter().map(|a| a.code()).collect();
                Ok(json!({
                    "entries": entries,
                    "actions": actions,
                    "retention_days": retention_days,
                    "max_entries": audit::MAX_ENTRIES,
                }))
            }
            "audit.export" => {
                let filter = filter(params, false)?;
                let entries = self.read(filter.clone()).await?;
                let rows = entries.len();
                let csv = tokio::task::spawn_blocking(move || audit::csv::to_csv(&entries))
                    .await
                    .map_err(|e| RpcError::internal(e.to_string()))?;
                let audit = Arc::clone(&self.state.read().await.audit);
                audit.record(NewEntry::new(
                    caller,
                    Action::AuditExported,
                    "audit_log",
                    json!({
                        "from_ms": filter.from_ms,
                        "to_ms": filter.to_ms,
                        "actor": filter.actor,
                        "action": filter.action,
                        "text": filter.text.as_deref().map(audit::redact::scrub_text),
                        "rows": rows,
                    }),
                    true,
                ));
                Ok(json!({ "csv": csv, "rows": rows }))
            }
            _ => Err(RpcError::method_not_found()),
        }
    }

    /// Entries matching `filter`, once everything recorded so far is stored.
    async fn read(&self, filter: Filter) -> Result<Vec<AuditRecord>, RpcError> {
        let (audit, db) = {
            let st = self.state.read().await;
            (Arc::clone(&st.audit), Arc::clone(&st.db))
        };
        audit.flush().await;
        tokio::task::spawn_blocking(move || {
            let conn = db
                .lock()
                .map_err(|_| RpcError::internal("The audit log is unavailable"))?;
            audit::store::list(&conn, &filter).map_err(|e| RpcError::internal(e.to_string()))
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tokio::sync::RwLock;

    use crate::accounts::{AccountsConfig, LocalUser, PasswordHash, Role};
    use crate::app_state::AppState;
    use crate::audit::{store, AuditRecord};
    use crate::config::AppConfig;
    use crate::ipc::handler::{IpcTransport, RpcHandler};
    use crate::pipeline::hwaccel::HwAccelKind;
    use crate::stats::test_support::{StaticCameras, StaticGpu, StaticIpc, StaticSystem};
    use crate::stats::PerformanceAggregator;
    use crate::viewer::capabilities::ViewerCapabilities;
    use crate::viewer::ViewerManager;
    use nw_core::stats::{GpuStatus, IpcMetrics, ProcessMetrics};

    struct Recorder {
        state: Arc<RwLock<AppState>>,
        handler: RpcHandler,
        path: std::path::PathBuf,
        /// Its own folder, when it has one (removed when done).
        dir: Option<std::path::PathBuf>,
    }

    impl Recorder {
        fn new(name: &str, config: AppConfig) -> Self {
            let path =
                std::env::temp_dir().join(format!("nw-audit-{name}-{}.json", uuid::Uuid::new_v4()));
            Self::at(path, None, config)
        }

        /// With its configuration in a folder of its own, for files kept
        /// next to it (the two-step sign-in key).
        fn in_own_dir(name: &str, config: AppConfig) -> Self {
            let dir =
                std::env::temp_dir().join(format!("nw-audit-{name}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self::at(dir.join("config.json"), Some(dir), config)
        }

        fn at(
            path: std::path::PathBuf,
            dir: Option<std::path::PathBuf>,
            config: AppConfig,
        ) -> Self {
            let _ = gstreamer::init();
            let state = Arc::new(RwLock::new(AppState::new(
                config,
                path.clone(),
                HwAccelKind::Software,
            )));
            let viewer = Arc::new(ViewerManager::new(
                HwAccelKind::Software,
                ViewerCapabilities::unavailable("no_overlay_sink"),
            ));
            let stats = Arc::new(PerformanceAggregator::new(
                Arc::new(StaticSystem(ProcessMetrics {
                    cpu_percent: 0.0,
                    rss_bytes: 0,
                    memory_percent: 0.0,
                    system_cpu_percent: None,
                    system_memory_percent: None,
                    network: None,
                    siblings: vec![],
                })),
                Arc::new(StaticGpu(GpuStatus::unavailable("test"))),
                Arc::new(StaticIpc(IpcMetrics::default())),
                Arc::new(StaticCameras(std::sync::Mutex::new(vec![]))),
            ));
            let handler = RpcHandler::new(Arc::clone(&state), viewer, stats);
            Self {
                state,
                handler,
                path,
                dir,
            }
        }

        /// A request through the IPC gate, as the server passes it on.
        async fn call(
            &self,
            method: &str,
            params: Value,
            session: Option<&str>,
            peer: Option<&str>,
        ) -> Value {
            let mut request =
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            if let Some(session) = session {
                request["session"] = json!(session);
            }
            self.handler
                .dispatch_gated_from(
                    request,
                    IpcTransport::Protected,
                    peer.map(|p| p.parse().unwrap()),
                )
                .await
        }

        async fn sign_in(&self, username: &str, password: &str) -> String {
            let answer = self
                .call(
                    "auth.login",
                    json!({"username": username, "password": password}),
                    None,
                    None,
                )
                .await;
            answer["result"]["token"]
                .as_str()
                .unwrap_or_else(|| panic!("signed in: {answer}"))
                .to_owned()
        }

        /// Every entry, oldest first.
        async fn entries(&self) -> Vec<AuditRecord> {
            let (audit, db) = {
                let st = self.state.read().await;
                (Arc::clone(&st.audit), Arc::clone(&st.db))
            };
            audit.flush().await;
            let conn = db.lock().unwrap();
            let mut rows = store::list(
                &conn,
                &store::Filter {
                    limit: 10_000,
                    ..store::Filter::default()
                },
            )
            .unwrap();
            rows.reverse();
            rows
        }

        /// Everything in the table, as text.
        async fn dump(&self) -> String {
            self.entries()
                .await
                .iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        }

        async fn done(&self) {
            self.state.write().await.stop_all();
            let _ = std::fs::remove_file(&self.path);
            if let Some(dir) = &self.dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }

        /// Turn two-step sign-in on for the user signed in as `token`, as
        /// the app does: their secret (base32) and recovery codes.
        async fn enrol(&self, token: &str, password: &str) -> (String, Vec<String>) {
            let begun = self
                .call(
                    "auth.two_step_begin",
                    json!({"token": token, "password": password}),
                    Some(token),
                    None,
                )
                .await;
            let base32 = begun["result"]["secret"]
                .as_str()
                .unwrap_or_else(|| panic!("begun: {begun}"))
                .to_owned();
            let secret =
                base32::decode(base32::Alphabet::Rfc4648 { padding: false }, &base32).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 0, 30, secret)
                .unwrap()
                .generate(now);
            let confirmed = self
                .call(
                    "auth.two_step_confirm",
                    json!({"token": token, "code": code}),
                    Some(token),
                    None,
                )
                .await;
            let codes = confirmed["result"]["recovery_codes"]
                .as_array()
                .unwrap_or_else(|| panic!("confirmed: {confirmed}"))
                .iter()
                .map(|c| c.as_str().unwrap().to_owned())
                .collect();
            (base32, codes)
        }

        /// `auth.login` with the right password from a client that asks
        /// for the code: the challenge.
        async fn challenge(&self, username: &str, password: &str, peer: Option<&str>) -> String {
            let answer = self
                .call(
                    "auth.login",
                    json!({"username": username, "password": password, "two_step": true}),
                    None,
                    peer,
                )
                .await;
            assert!(answer["result"]["token"].is_null(), "{answer}");
            answer["result"]["two_step"]["challenge"]
                .as_str()
                .unwrap_or_else(|| panic!("challenge: {answer}"))
                .to_owned()
        }
    }

    /// An entry's details, as JSON (null when it has none).
    fn details_of(entry: &AuditRecord) -> Value {
        serde_json::from_str(&entry.details).unwrap_or(Value::Null)
    }

    fn summary(entries: &[AuditRecord]) -> Vec<(String, String, String, &'static str)> {
        entries
            .iter()
            .map(|e| {
                (
                    e.actor.clone(),
                    e.action.clone(),
                    e.target.clone(),
                    e.result,
                )
            })
            .collect()
    }

    fn row(
        actor: &str,
        action: &str,
        target: &str,
        result: &'static str,
    ) -> (String, String, String, &'static str) {
        (actor.into(), action.into(), target.into(), result)
    }

    fn user(name: &str, role: Role, password: &str) -> LocalUser {
        LocalUser {
            username: name.into(),
            role,
            cameras: vec![],
            password: PasswordHash::new(password).unwrap(),
            two_step: None,
        }
    }

    fn accounts_on() -> AppConfig {
        AppConfig {
            accounts: AccountsConfig {
                enabled: true,
                users: vec![
                    user("root", Role::Admin, "root-password-1"),
                    user("guard", Role::Viewer, "guard-password-1"),
                ],
                ..Default::default()
            },
            ..AppConfig::default()
        }
    }

    fn camera_params(id: &str, name: &str, url: &str) -> Value {
        let mut camera = nw_core::camera::CameraConfig::new(name, url);
        camera.id = id.into();
        serde_json::to_value(&camera).unwrap()
    }

    #[tokio::test]
    async fn sign_in_success_failure_unknown_and_lockout_are_audited() {
        let recorder = Recorder::new("sign-in", accounts_on());
        let peer = Some("192.0.2.10:5000");
        let wrong = recorder
            .call(
                "auth.login",
                json!({"username": "guard", "password": "first-wrong-guess"}),
                None,
                peer,
            )
            .await;
        assert!(wrong["error"].is_object());
        recorder
            .call(
                "auth.login",
                json!({"username": "nobody", "password": "nobody-guess-1"}),
                None,
                None,
            )
            .await;
        // A password typed into the name field is not written either.
        recorder
            .call(
                "auth.login",
                json!({"username": "typed my pass!", "password": "x"}),
                None,
                None,
            )
            .await;
        recorder.sign_in("ROOT", "root-password-1").await;
        for n in 0..4 {
            recorder
                .call(
                    "auth.login",
                    json!({"username": "guard", "password": format!("more-wrong-{n}")}),
                    None,
                    None,
                )
                .await;
        }
        let locked = recorder
            .call(
                "auth.login",
                json!({"username": "guard", "password": "guard-password-1"}),
                None,
                None,
            )
            .await;
        assert!(locked["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with(crate::accounts::LOCKED_OUT_PREFIX));
        let entries = recorder.entries().await;
        let dump = recorder.dump().await;
        recorder.done().await;

        let mut expected = vec![
            row("unknown", "sign_in_failed", "guard", "failed"),
            row("unknown", "sign_in_failed", "nobody", "failed"),
            row("unknown", "sign_in_failed", "[invalid name]", "failed"),
            row("root", "sign_in_ok", "root", "ok"),
        ];
        expected.extend((0..4).map(|_| row("unknown", "sign_in_failed", "guard", "failed")));
        expected.push(row("unknown", "sign_in_failed", "guard", "failed"));
        assert_eq!(summary(&entries), expected);
        let reasons: Vec<&str> = entries.iter().map(|e| e.details.as_str()).collect();
        assert_eq!(reasons[0], r#"{"reason":"wrong_password"}"#);
        assert_eq!(reasons[1], r#"{"reason":"unknown_user"}"#);
        assert_eq!(reasons[3], "");
        assert_eq!(reasons[8], r#"{"reason":"locked_out"}"#);
        assert_eq!(entries[0].source, "192.0.2.10");
        for password in [
            "first-wrong-guess",
            "nobody-guess-1",
            "typed my pass",
            "root-password-1",
            "more-wrong-",
            "guard-password-1",
        ] {
            assert!(
                !dump.contains(password),
                "{password} in the audit log: {dump}"
            );
        }
    }

    /// A two-step sign-in is one entry, written when its code is checked:
    /// the right password alone (a challenge) writes none, and the entry
    /// never holds the code, the challenge, the secret or a token.
    #[tokio::test]
    async fn a_two_step_sign_in_is_audited_once_when_its_code_is_checked() {
        let recorder = Recorder::in_own_dir("two-step", accounts_on());
        let peer = Some("192.0.2.10:5000");
        let token = recorder.sign_in("guard", "guard-password-1").await;
        let (base32, codes) = recorder.enrol(&token, "guard-password-1").await;
        let before = recorder.entries().await.len();

        // Without two-step sign-in nothing changes: signed in, at once.
        let root = recorder.sign_in("root", "root-password-1").await;
        // The right password gives a challenge: not signed in yet.
        let challenge = recorder.challenge("guard", "guard-password-1", peer).await;
        let at_challenge = recorder.entries().await.len();
        // The code finishes it.
        let signed_in = recorder
            .call(
                "auth.login_code",
                json!({"challenge": challenge, "code": codes[0]}),
                None,
                peer,
            )
            .await;
        let session = signed_in["result"]["token"]
            .as_str()
            .unwrap_or_else(|| panic!("signed in: {signed_in}"))
            .to_owned();
        assert_eq!(signed_in["result"]["user"]["username"], "guard");
        let entries = recorder.entries().await;
        let dump = recorder.dump().await;
        recorder.done().await;

        assert_eq!(at_challenge, before + 1, "nothing at the challenge");
        let new = &entries[before..];
        assert_eq!(
            summary(new),
            [
                row("root", "sign_in_ok", "root", "ok"),
                row("guard", "sign_in_ok", "guard", "ok"),
            ]
        );
        assert_eq!(new[0].details, "");
        assert_eq!(details_of(&new[1]), json!({"second_step": true}));
        assert_eq!(new[1].source, "192.0.2.10");
        for secret in [
            challenge.as_str(),
            codes[0].as_str(),
            codes[0].replace('-', "").as_str(),
            base32.as_str(),
            session.as_str(),
            token.as_str(),
            root.as_str(),
            "guard-password-1",
        ] {
            assert!(!dump.contains(secret), "{secret} in the audit log: {dump}");
        }
    }

    /// A refused code is a failed sign-in of the user the challenge was
    /// for, with the reason; a challenge given up on is no sign-in at all.
    #[tokio::test]
    async fn a_refused_or_abandoned_code_step_is_no_sign_in() {
        let recorder = Recorder::in_own_dir("two-step-refused", accounts_on());
        let token = recorder.sign_in("guard", "guard-password-1").await;
        let (_, codes) = recorder.enrol(&token, "guard-password-1").await;
        let before = recorder.entries().await.len();
        // A recovery code that was never given.
        let wrong = "AAAAAAAAAAAAAAAA";
        let code_step = |challenge: &str, code: &str| {
            recorder.call(
                "auth.login_code",
                json!({"challenge": challenge, "code": code}),
                None,
                None,
            )
        };

        // A client that cannot ask for the code: the right password, but
        // no session.
        let old = recorder
            .call(
                "auth.login",
                json!({"username": "guard", "password": "guard-password-1"}),
                None,
                None,
            )
            .await;
        assert_eq!(
            old["error"]["code"],
            crate::ipc::accounts_handler::TWO_STEP_REQUIRED
        );
        // Abandoned after the password: nothing.
        recorder.challenge("guard", "guard-password-1", None).await;
        // Three wrong codes end a challenge; the right one is then too late.
        let first = recorder.challenge("guard", "guard-password-1", None).await;
        for _ in 0..3 {
            let refused = code_step(&first, wrong).await;
            assert!(refused["error"].is_object(), "{refused}");
        }
        let late = code_step(&first, &codes[0]).await;
        assert!(late["error"].is_object(), "{late}");
        // Five wrong passwords or codes lock the name out, right code or not.
        let second = recorder.challenge("guard", "guard-password-1", None).await;
        for _ in 0..2 {
            code_step(&second, wrong).await;
        }
        let locked = code_step(&second, &codes[0]).await;
        assert!(
            locked["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with(crate::accounts::LOCKED_OUT_PREFIX),
            "{locked}"
        );
        code_step("not-a-challenge", "123456").await;
        let missing = recorder
            .call("auth.login_code", json!({"challenge": second}), None, None)
            .await;
        assert!(missing["error"].is_object(), "{missing}");
        let entries = recorder.entries().await;

        // With sign-in off there is nothing to sign in to: not recorded.
        let root = recorder.sign_in("root", "root-password-1").await;
        recorder
            .call(
                "accounts.set_enabled",
                json!({"enabled": false}),
                Some(&root),
                None,
            )
            .await;
        let off = recorder.entries().await.len();
        let answer = code_step(&second, &codes[1]).await;
        assert!(answer["error"].is_object(), "{answer}");
        let still = recorder.entries().await.len();
        let dump = recorder.dump().await;
        recorder.done().await;

        let new = &entries[before..];
        let failed = |target: &str| row("unknown", "sign_in_failed", target, "failed");
        assert_eq!(
            summary(new),
            [
                failed("guard"),
                failed("guard"),
                failed("guard"),
                failed("guard"),
                failed("[unknown]"),
                failed("guard"),
                failed("guard"),
                failed("guard"),
                failed("[unknown]"),
                failed("guard"),
            ]
        );
        let reasons: Vec<Value> = new.iter().map(details_of).collect();
        let code_step_failed = |reason: &str| json!({"reason": reason, "second_step": true});
        assert_eq!(
            reasons,
            [
                json!({"reason": "second_step_not_supported"}),
                code_step_failed("wrong_code"),
                code_step_failed("wrong_code"),
                code_step_failed("wrong_code"),
                code_step_failed("challenge_invalid"),
                code_step_failed("wrong_code"),
                code_step_failed("wrong_code"),
                code_step_failed("locked_out"),
                code_step_failed("challenge_invalid"),
                code_step_failed("invalid_request"),
            ]
        );
        assert_eq!(still, off, "nothing recorded with sign-in off");
        for secret in [
            first.as_str(),
            second.as_str(),
            wrong,
            codes[0].as_str(),
            codes[0].replace('-', "").as_str(),
            codes[1].as_str(),
            "guard-password-1",
        ] {
            assert!(!dump.contains(secret), "{secret} in the audit log: {dump}");
        }
    }

    #[tokio::test]
    async fn sign_out_and_password_change_are_audited() {
        let recorder = Recorder::new("sign-out", accounts_on());
        let token = recorder.sign_in("guard", "guard-password-1").await;
        let wrong = recorder
            .call(
                "auth.change_password",
                json!({"token": token, "current": "not-the-current-1", "new": "new-password-1"}),
                Some(&token),
                None,
            )
            .await;
        assert!(wrong["error"].is_object());
        let changed = recorder
            .call(
                "auth.change_password",
                json!({"token": token, "current": "guard-password-1", "new": "new-password-2"}),
                Some(&token),
                None,
            )
            .await;
        assert!(changed["error"].is_null(), "{changed}");
        let token = recorder.sign_in("guard", "new-password-2").await;
        recorder
            .call("auth.logout", json!({"token": token}), None, None)
            .await;
        // A token that is no session ends nothing.
        recorder
            .call("auth.logout", json!({"token": "forged"}), None, None)
            .await;
        let entries = recorder.entries().await;
        let dump = recorder.dump().await;
        recorder.done().await;

        assert_eq!(
            summary(&entries),
            [
                row("guard", "sign_in_ok", "guard", "ok"),
                row("guard", "password_changed", "guard", "failed"),
                row("guard", "password_changed", "guard", "ok"),
                row("guard", "sign_in_ok", "guard", "ok"),
                row("guard", "sign_out", "guard", "ok"),
            ]
        );
        assert_eq!(
            entries[1].details,
            r#"{"error":"The current password is wrong"}"#
        );
        for password in [
            "not-the-current-1",
            "new-password-1",
            "new-password-2",
            "guard-password-1",
        ] {
            assert!(!dump.contains(password), "{password}: {dump}");
        }
    }

    #[tokio::test]
    async fn users_created_changed_reset_and_deleted_are_audited_without_hashes() {
        let recorder = Recorder::new("users", accounts_on());
        let root = recorder.sign_in("root", "root-password-1").await;
        let admin = Some(root.as_str());
        let added = recorder
            .call(
                "accounts.set_user",
                json!({"username": "op", "role": "operator", "password": "op-password-1"}),
                admin,
                None,
            )
            .await;
        assert!(added["error"].is_null(), "{added}");
        recorder
            .call(
                "accounts.set_user",
                json!({"username": "op", "role": "viewer", "cameras": [], "password": "op-password-2"}),
                admin,
                None,
            )
            .await;
        let refused = recorder
            .call(
                "accounts.set_user",
                json!({"username": "nopass", "role": "viewer"}),
                admin,
                None,
            )
            .await;
        assert!(refused["error"].is_object());
        recorder
            .call(
                "accounts.remove_user",
                json!({"username": "op"}),
                admin,
                None,
            )
            .await;
        let entries = recorder.entries().await;
        let dump = recorder.dump().await;
        let hashes: Vec<String> = recorder
            .state
            .read()
            .await
            .config
            .accounts
            .users
            .iter()
            .flat_map(|u| [u.password.salt.clone(), u.password.hash.clone()])
            .collect();
        recorder.done().await;

        assert_eq!(
            summary(&entries[1..]),
            [
                row("root", "user_created", "op", "ok"),
                row("root", "user_changed", "op", "ok"),
                row("root", "user_created", "nopass", "failed"),
                row("root", "user_deleted", "op", "ok"),
            ]
        );
        assert_eq!(entries[1].details, r#"{"cameras":[],"role":"operator"}"#);
        assert_eq!(
            entries[2].details,
            r#"{"password_reset":true,"role":{"new":"viewer","old":"operator"}}"#
        );
        assert_eq!(
            entries[3].details,
            r#"{"error":"a new user needs a password"}"#
        );
        for secret in ["op-password-1", "op-password-2", "salt", "iterations"]
            .into_iter()
            .map(str::to_owned)
            .chain(hashes)
        {
            assert!(!dump.contains(&secret), "{secret}: {dump}");
        }
    }

    #[tokio::test]
    async fn sign_in_requirement_change_is_audited() {
        let mut config = accounts_on();
        config.accounts.enabled = false;
        let recorder = Recorder::new("requirement", config);
        recorder
            .call("accounts.set_enabled", json!({"enabled": true}), None, None)
            .await;
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(
            summary(&entries),
            [row(
                "unknown",
                "sign_in_requirement_changed",
                "accounts.enabled",
                "ok"
            )]
        );
        assert_eq!(entries[0].details, r#"{"new":true,"old":false}"#);
    }

    #[tokio::test]
    async fn settings_changes_record_key_old_and_new() {
        let recorder = Recorder::new("settings", AppConfig::default());
        let before = recorder.state.read().await.config.recording.segment_minutes;
        recorder
            .call(
                "config.set",
                json!({"recording": {"segment_minutes": before + 5}}),
                None,
                None,
            )
            .await;
        // The desktop saves its layout as windows move: not audited.
        recorder
            .call(
                "config.set",
                json!({"wall": {"rows": 5}, "ui": {"theme": "light"}, "desktop": {"windows": []}}),
                None,
                None,
            )
            .await;
        let refused = recorder
            .call(
                "config.set",
                json!({"events": {"retention_days": 99999}}),
                None,
                None,
            )
            .await;
        assert!(refused["error"].is_object());
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(
            summary(&entries),
            [
                row(
                    "unknown",
                    "setting_changed",
                    "recording.segment_minutes",
                    "ok"
                ),
                row("unknown", "setting_changed", "config.set", "failed"),
            ]
        );
        assert_eq!(
            entries[0].details,
            json!({"old": before, "new": before + 5}).to_string()
        );
    }

    #[tokio::test]
    async fn time_zone_changes_are_audited_like_other_settings() {
        let _zone = crate::local_time::testing::change().await;
        let recorder = Recorder::new("timezone", AppConfig::default());
        recorder
            .call("config.set", json!({"timezone": "Asia/Tokyo"}), None, None)
            .await;
        let refused = recorder
            .call("config.set", json!({"timezone": "+09:00"}), None, None)
            .await;
        recorder
            .call("config.set", json!({"timezone": ""}), None, None)
            .await;
        assert!(refused["error"].is_object());
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(
            summary(&entries),
            [
                row("unknown", "setting_changed", "timezone", "ok"),
                row("unknown", "setting_changed", "config.set", "failed"),
                row("unknown", "setting_changed", "timezone", "ok"),
            ]
        );
        assert_eq!(entries[0].details, r#"{"new":"Asia/Tokyo","old":null}"#);
        assert_eq!(entries[2].details, r#"{"new":null,"old":"Asia/Tokyo"}"#);
    }

    #[tokio::test]
    async fn changing_audit_retention_is_audited() {
        let recorder = Recorder::new("retention", AppConfig::default());
        recorder
            .call(
                "config.set",
                json!({"audit": {"retention_days": 30}}),
                None,
                None,
            )
            .await;
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(
            summary(&entries),
            [row(
                "unknown",
                "setting_changed",
                "audit.retention_days",
                "ok"
            )]
        );
        assert_eq!(entries[0].details, r#"{"new":30,"old":90}"#);
    }

    #[tokio::test]
    async fn camera_add_edit_remove_are_audited_with_changed_fields() {
        let recorder = Recorder::new("cameras", AppConfig::default());
        let added = recorder
            .call(
                "camera.add",
                camera_params("cam-1", "Gate", "rtsp://192.0.2.5/1"),
                None,
                None,
            )
            .await;
        assert!(added["error"].is_null(), "{added}");
        let mut edited = added["result"].clone();
        edited["url"] = json!("rtsp://192.0.2.6/1");
        edited["name"] = json!("Front Gate");
        recorder.call("camera.update", edited, None, None).await;
        let missing = recorder
            .call(
                "camera.update",
                camera_params("cam-9", "Ghost", "rtsp://x/"),
                None,
                None,
            )
            .await;
        assert!(missing["error"].is_object());
        recorder
            .call("camera.remove", json!({"id": "cam-1"}), None, None)
            .await;
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(
            summary(&entries),
            [
                row("unknown", "camera_added", "Gate", "ok"),
                row("unknown", "camera_changed", "Front Gate", "ok"),
                row("unknown", "camera_changed", "cam-9", "failed"),
                row("unknown", "camera_removed", "Front Gate", "ok"),
            ]
        );
        let changed: Value = serde_json::from_str(&entries[1].details).unwrap();
        assert_eq!(changed["camera_id"], "cam-1");
        assert_eq!(
            changed["changed"],
            json!({
                "name": {"old": "Gate", "new": "Front Gate"},
                "url": {"old": "rtsp://192.0.2.5/1", "new": "rtsp://192.0.2.6/1"},
            })
        );
        assert_eq!(entries[3].details, r#"{"camera_id":"cam-1"}"#);
    }

    #[tokio::test]
    async fn export_start_and_event_delete_are_audited() {
        let mut config = AppConfig::default();
        let mut camera = nw_core::camera::CameraConfig::new("Gate", "rtsp://192.0.2.5/1");
        camera.id = "cam-1".into();
        config.cameras.push(camera);
        let recorder = Recorder::new("export", config);
        let export = recorder
            .call(
                "export.start",
                json!({"camera_id": "cam-1", "start_ms": 1_000, "end_ms": 61_000}),
                None,
                None,
            )
            .await;
        let bookmark = recorder
            .call(
                "events.bookmark",
                json!({"camera_id": "cam-1", "note": "door"}),
                None,
                None,
            )
            .await;
        let id = bookmark["result"]["id"].as_i64().unwrap();
        let deleted = recorder
            .call("events.delete", json!({"ids": [id]}), None, None)
            .await;
        assert_eq!(deleted["result"]["deleted"], 1);
        let entries = recorder.entries().await;
        recorder.done().await;

        // No recordings in that range: the export is refused, and that too
        // is recorded.
        let exported = if export["error"].is_object() {
            "failed"
        } else {
            "ok"
        };
        assert_eq!(
            summary(&entries),
            [
                row("unknown", "recording_exported", "Gate", exported),
                row("unknown", "event_deleted", &id.to_string(), "ok"),
            ]
        );
        let details: Value = serde_json::from_str(&entries[0].details).unwrap();
        assert_eq!(details["camera_id"], "cam-1");
        assert_eq!(
            (details["start_ms"].as_i64(), details["end_ms"].as_i64()),
            (Some(1_000), Some(61_000))
        );
        assert_eq!(
            entries[1].details,
            json!({"ids": [id], "count": 1}).to_string()
        );
    }

    #[tokio::test]
    async fn entries_carry_actor_source_action_target_and_result() {
        let recorder = Recorder::new("fields", accounts_on());
        let root = recorder.sign_in("root", "root-password-1").await;
        for peer in [
            "192.0.2.10:5000",
            "127.0.0.1:7676",
            "[::ffff:127.0.0.1]:7676",
        ] {
            recorder
                .call(
                    "camera.update",
                    camera_params("cam-9", "Ghost", "rtsp://x/"),
                    Some(&root),
                    Some(peer),
                )
                .await;
        }
        // Without sign-in nobody is named.
        recorder
            .call(
                "accounts.set_enabled",
                json!({"enabled": false}),
                Some(&root),
                None,
            )
            .await;
        recorder
            .call("config.set", json!({"site_name": "Shop"}), None, None)
            .await;
        // The recorder's own requests.
        recorder
            .handler
            .dispatch(&json!({"jsonrpc": "2.0", "id": 1, "method": "config.set",
                "params": {"site_name": "Shop 2"}}))
            .await;
        let entries = recorder.entries().await;
        recorder.done().await;
        let fields: Vec<(String, String, String, String, &str)> = entries
            .iter()
            .skip(1)
            .map(|e| {
                (
                    e.actor.clone(),
                    e.source.clone(),
                    e.action.clone(),
                    e.target.clone(),
                    e.result,
                )
            })
            .collect();
        let at = |actor: &str, source: &str, action: &str, target: &str, result| {
            (
                actor.to_owned(),
                source.to_owned(),
                action.to_owned(),
                target.to_owned(),
                result,
            )
        };
        assert_eq!(
            fields,
            [
                at("root", "192.0.2.10", "camera_changed", "cam-9", "failed"),
                at("root", "", "camera_changed", "cam-9", "failed"),
                at("root", "", "camera_changed", "cam-9", "failed"),
                at(
                    "root",
                    "",
                    "sign_in_requirement_changed",
                    "accounts.enabled",
                    "ok"
                ),
                at("unknown", "", "setting_changed", "site_name", "ok"),
                at("system", "", "setting_changed", "site_name", "ok"),
            ]
        );
        assert!(entries.windows(2).all(|w| w[1].id > w[0].id));
        let now = crate::events::now_ms();
        assert!(entries
            .iter()
            .all(|e| (now - 60_000..=now).contains(&e.ts_ms)));
    }

    #[tokio::test]
    async fn no_secret_reaches_the_audit_log() {
        let recorder = Recorder::new("secrets", AppConfig::default());
        let mut camera = camera_params("cam-1", "Gate", "rtsp://u:cam-secret@192.0.2.5/1");
        camera["username"] = json!("cam-login");
        camera["password_b64"] = json!("Y2FtLXBhc3N3b3Jk");
        recorder
            .call("camera.add", camera.clone(), None, None)
            .await;
        camera["url"] = json!("rtsp://u:cam-secret-2@192.0.2.6/1");
        camera["password_b64"] = json!("Y2FtLXBhc3N3b3JkLTI=");
        recorder.call("camera.update", camera, None, None).await;
        let mqtt = recorder
            .call(
                "mqtt.set",
                json!({"enabled": false, "host": "broker.invalid", "username": "mqtt-login",
                    "password": "mqtt-secret"}),
                None,
                None,
            )
            .await;
        assert!(mqtt["error"].is_null(), "{mqtt}");
        // Restreaming's login: neither its name, its password nor the HA1
        // stored for it is written, on the first change or a later one.
        let restream = recorder
            .call(
                "restream.update",
                json!({"config": {"enabled": false, "port": 9554, "access": {
                    "require_login": true, "username": "rtsp-login", "password": "rtsp-secret"}}}),
                None,
                None,
            )
            .await;
        assert!(restream["error"].is_null(), "{restream}");
        let restream = recorder
            .call(
                "restream.update",
                json!({"config": {"access": {
                    "require_login": true, "username": "rtsp-login-2", "password": "rtsp-secret-2"}}}),
                None,
                None,
            )
            .await;
        assert!(restream["error"].is_null(), "{restream}");
        let restream = recorder
            .call(
                "restream.add_stream",
                json!({"stream": {"name": "Shop", "kind": "smart", "access": {
                    "mode": "own", "username": "rtsp-login-3", "password": "rtsp-secret-3"}}}),
                None,
                None,
            )
            .await;
        assert!(restream["error"].is_null(), "{restream}");
        let restream_ha1s = [
            crate::restream::config::password_ha1("rtsp-login-3", "rtsp-secret-3"),
            crate::restream::config::password_ha1("rtsp-login", "rtsp-secret"),
            crate::restream::config::password_ha1("rtsp-login-2", "rtsp-secret-2"),
        ];
        let alerts = recorder
            .call(
                "alerts.set",
                json!({"channels": [
                    {"id": "tg", "name": "Phone", "kind": "telegram",
                     "bot_token": "123456:TelegramSecretToken0123456789", "chat_id": "42"},
                    {"id": "hook", "name": "Hook", "kind": "webhook",
                     "url": "https://hooks.example.invalid/hook-path-secret",
                     "secret": "webhook-secret"},
                ], "rules": []}),
                None,
                None,
            )
            .await;
        assert!(alerts["error"].is_null(), "{alerts}");
        recorder
            .call(
                "plugins.credentials",
                json!({"server": "counter", "credential": "plugin-secret"}),
                None,
                None,
            )
            .await;
        recorder
            .call(
                "accounts.set_user",
                json!({"username": "root", "role": "admin", "password": "user-secret-1"}),
                None,
                None,
            )
            .await;
        recorder
            .call(
                "config.set",
                json!({"site_name": "rtsp://u:path-secret@h/x"}),
                None,
                None,
            )
            .await;
        let entries = recorder.entries().await;
        let dump = recorder.dump().await;
        let csv = recorder.call("audit.export", json!({}), None, None).await;
        recorder.done().await;
        let csv = csv["result"]["csv"].as_str().unwrap().to_owned();
        assert!(csv.lines().count() > entries.len(), "{csv}");

        let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
        for action in [
            "camera_added",
            "camera_changed",
            "setting_changed",
            "user_created",
        ] {
            assert!(actions.contains(&action), "{action} in {actions:?}");
        }
        assert!(entries
            .iter()
            .any(|e| e.target == "plugins.credentials" && e.details.contains("[redacted]")));
        for secret in [
            "cam-secret",
            "cam-login",
            "Y2FtLXBhc3N3b3Jk",
            "mqtt-login",
            "mqtt-secret",
            "TelegramSecretToken",
            "hook-path-secret",
            "webhook-secret",
            "plugin-secret",
            "user-secret-1",
            "path-secret",
            "rtsp-login",
            "rtsp-secret",
            restream_ha1s[0].as_str(),
            restream_ha1s[1].as_str(),
            restream_ha1s[2].as_str(),
        ] {
            assert!(!dump.contains(secret), "{secret} in the audit log: {dump}");
            assert!(!csv.contains(secret), "{secret} in the export: {csv}");
        }
        // The change itself is still recorded.
        assert!(
            entries
                .iter()
                .any(|e| e.action == "setting_changed" && e.target.starts_with("restream.")),
            "{dump}"
        );
        assert!(
            entries.iter().any(|e| e.target == "restream.streams"),
            "{dump}"
        );
    }

    /// Store an entry as if made at `at_ms`.
    async fn seed(
        recorder: &Recorder,
        at_ms: i64,
        actor: &str,
        action: crate::audit::Action,
        target: &str,
    ) {
        let audit = Arc::clone(&recorder.state.read().await.audit);
        let mut entry = crate::audit::NewEntry::new(
            &crate::audit::Caller {
                actor: actor.into(),
                source: String::new(),
                label: None,
            },
            action,
            target,
            json!({"note": format!("about {target}")}),
            true,
        );
        entry.at_ms = at_ms;
        audit.record(entry);
    }

    #[tokio::test]
    async fn audit_list_filters_by_time_actor_action_and_text_and_pages() {
        use crate::audit::Action;
        let recorder = Recorder::new("list", AppConfig::default());
        seed(&recorder, 1_000, "ann", Action::CameraRemoved, "Front Gate").await;
        seed(&recorder, 2_000, "bob", Action::SignInOk, "bob").await;
        seed(
            &recorder,
            3_000,
            "ann",
            Action::SettingChanged,
            "recording.segment_minutes",
        )
        .await;
        seed(&recorder, 4_000, "ann", Action::CameraAdded, "Yard").await;
        let list = |params: Value| recorder.call("audit.list", params, None, None);
        let targets = |answer: &Value| -> Vec<String> {
            answer["result"]["entries"]
                .as_array()
                .unwrap_or_else(|| panic!("{answer}"))
                .iter()
                .map(|e| e["target"].as_str().unwrap().to_owned())
                .collect()
        };
        let all = list(json!({})).await;
        assert_eq!(
            targets(&all),
            ["Yard", "recording.segment_minutes", "bob", "Front Gate"],
            "newest first"
        );
        assert_eq!(all["result"]["retention_days"], 90);
        assert_eq!(all["result"]["max_entries"], 100_000);
        assert_eq!(all["result"]["actions"][0], "sign_in_ok");
        let first = &all["result"]["entries"][3];
        assert_eq!(first["ts_ms"], 1_000);
        assert_eq!(first["actor"], "ann");
        assert_eq!(first["action"], "camera_removed");
        assert_eq!(first["result"], "ok");
        assert_eq!(first["details"], r#"{"note":"about Front Gate"}"#);

        assert_eq!(targets(&list(json!({"actor": "BOB"})).await), ["bob"]);
        assert_eq!(
            targets(&list(json!({"action": "camera_added"})).await),
            ["Yard"]
        );
        assert_eq!(
            targets(&list(json!({"from_ms": 1_500, "to_ms": 3_000})).await),
            ["recording.segment_minutes", "bob"]
        );
        assert_eq!(
            targets(&list(json!({"text": "front"})).await),
            ["Front Gate"]
        );
        // Paging: two at a time.
        let page = list(json!({"limit": 2})).await;
        assert_eq!(targets(&page), ["Yard", "recording.segment_minutes"]);
        let last = page["result"]["entries"][1]["id"].as_i64().unwrap();
        let next = list(json!({"limit": 2, "before_id": last})).await;
        assert_eq!(targets(&next), ["bob", "Front Gate"]);

        let unknown = list(json!({"action": "deleted_everything"})).await;
        assert_eq!(
            unknown["error"]["message"],
            "Unknown action 'deleted_everything'"
        );
        let long = list(json!({"text": "x".repeat(201)})).await;
        assert!(long["error"].is_object());
        let bad = list(json!({"from_ms": "yesterday"})).await;
        assert!(bad["error"].is_object());
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(entries.len(), 4, "reading the log adds nothing");
    }

    #[tokio::test]
    async fn audit_export_returns_csv_and_is_itself_audited() {
        use crate::audit::Action;
        let recorder = Recorder::new("export-csv", AppConfig::default());
        seed(
            &recorder,
            1_000,
            "ann",
            Action::CameraRemoved,
            "=HYPERLINK(\"x\")",
        )
        .await;
        seed(&recorder, 2_000, "bob", Action::SignInOk, "bob").await;
        let answer = recorder
            .call(
                "audit.export",
                json!({"actor": "ann", "limit": 1, "before_id": 1}),
                None,
                Some("192.0.2.10:5000"),
            )
            .await;
        let entries = recorder.entries().await;
        recorder.done().await;
        assert_eq!(answer["result"]["rows"], 1, "{answer}");
        assert_eq!(
            answer["result"]["csv"],
            "id,time_utc,user,source,action,target,details,result\r\n\
             1,1970-01-01T00:00:01Z,ann,,camera_removed,\"'=HYPERLINK(\"\"x\"\")\",\
             \"{\"\"note\"\":\"\"about =HYPERLINK(\\\"\"x\\\"\")\"\"}\",ok\r\n"
        );
        let exported = entries.last().unwrap();
        assert_eq!(
            (exported.actor.as_str(), exported.source.as_str()),
            ("unknown", "192.0.2.10")
        );
        assert_eq!(exported.action, "audit_exported");
        let details: Value = serde_json::from_str(&exported.details).unwrap();
        assert_eq!(details["rows"], 1);
        assert_eq!(details["actor"], "ann");
    }

    #[tokio::test]
    async fn an_export_of_every_kept_entry_is_quick() {
        let recorder = Recorder::new("export-cap", AppConfig::default());
        {
            let db = Arc::clone(&recorder.state.read().await.db);
            let mut conn = db.lock().unwrap();
            let tx = conn.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO audit_log (ts, actor, source, action, target, details, ok) \
                         VALUES (?1, 'ann', '192.0.2.10', 'setting_changed', ?2, \
                         '{\"old\":1,\"new\":2}', 1)",
                    )
                    .unwrap();
                for n in 0..crate::audit::MAX_ENTRIES {
                    insert
                        .execute(rusqlite::params![n, format!("recording.k{n}")])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let started = std::time::Instant::now();
        let answer = recorder.call("audit.export", json!({}), None, None).await;
        let elapsed = started.elapsed();
        recorder.done().await;
        assert_eq!(answer["result"]["rows"], crate::audit::MAX_ENTRIES);
        println!("exported {} rows in {elapsed:?}", crate::audit::MAX_ENTRIES);
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    }

    #[tokio::test]
    async fn a_broken_audit_table_does_not_fail_the_action() {
        let recorder = Recorder::new("broken", AppConfig::default());
        let db = Arc::clone(&recorder.state.read().await.db);
        db.lock()
            .unwrap()
            .execute_batch("DROP TABLE audit_log;")
            .unwrap();
        let added = recorder
            .call(
                "camera.add",
                camera_params("cam-1", "Gate", "rtsp://192.0.2.5/1"),
                None,
                None,
            )
            .await;
        let set = recorder
            .call("config.set", json!({"site_name": "Shop"}), None, None)
            .await;
        let audit = Arc::clone(&recorder.state.read().await.audit);
        audit.flush().await;
        let stored = recorder.state.read().await.config.clone();
        recorder.done().await;
        assert!(added["error"].is_null(), "{added}");
        assert!(set["error"].is_null(), "{set}");
        assert_eq!(stored.cameras.len(), 1);
        assert_eq!(stored.site_name, "Shop");
    }
}
