//! Directory sign-in through the accounts handler, with a fake directory.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::*;
use crate::accounts::directory::recheck::{self, Outcome};
use crate::accounts::directory::{DirectoryClient, DirectoryError};
use crate::accounts::Role;
use crate::app_state::AppState;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use tokio::sync::RwLock;

const SERVICE_PASSWORD: &str = "service-secret-1";
const T0: u64 = 1_700_000_000;

#[derive(Clone)]
struct Person {
    login: String,
    /// Another name they sign in with (a user principal name).
    upn: String,
    password: String,
    groups: Vec<String>,
    disabled: bool,
}

/// A directory in memory. It refuses an empty password the way the real
/// client does, and records every name it is asked about.
#[derive(Default)]
struct FakeDirectory {
    people: Mutex<HashMap<String, Person>>,
    down: AtomicBool,
    asked: Mutex<Vec<String>>,
}

fn group(name: &str) -> String {
    format!("CN={name},OU=Groups,DC=example,DC=com")
}

impl FakeDirectory {
    fn add(&self, login: &str, groups: &[&str], disabled: bool) {
        self.people.lock().unwrap().insert(
            login.to_owned(),
            Person {
                login: login.to_owned(),
                upn: format!("{login}@example.com"),
                password: format!("{login}-directory-pw"),
                groups: groups.iter().map(|g| group(g)).collect(),
                disabled,
            },
        );
    }

    fn set_groups(&self, login: &str, groups: &[&str]) {
        if let Some(person) = self.people.lock().unwrap().get_mut(login) {
            person.groups = groups.iter().map(|g| group(g)).collect();
        }
    }

    fn set_disabled(&self, login: &str) {
        if let Some(person) = self.people.lock().unwrap().get_mut(login) {
            person.disabled = true;
        }
    }

    fn remove(&self, login: &str) {
        self.people.lock().unwrap().remove(login);
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn find(&self, bind_password: &str, typed: &str) -> Result<Person, DirectoryError> {
        self.asked.lock().unwrap().push(typed.to_owned());
        if self.down.load(Ordering::SeqCst) {
            return Err(DirectoryError::Unreachable("timed out".into()));
        }
        if bind_password != SERVICE_PASSWORD {
            return Err(DirectoryError::ServiceBind(
                "wrong bind DN or password".into(),
            ));
        }
        let people = self.people.lock().unwrap();
        people
            .values()
            .find(|p| p.login.eq_ignore_ascii_case(typed) || p.upn.eq_ignore_ascii_case(typed))
            .cloned()
            .ok_or(DirectoryError::NotFound)
    }
}

fn account_of(person: &Person) -> DirectoryAccount {
    DirectoryAccount {
        dn: format!("CN={},OU=People,DC=example,DC=com", person.login),
        login: person.login.clone(),
        groups: person.groups.clone(),
        disabled: person.disabled,
    }
}

#[async_trait::async_trait]
impl DirectoryClient for FakeDirectory {
    async fn authenticate(
        &self,
        _config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
        password: &str,
    ) -> Result<DirectoryAccount, DirectoryError> {
        if password.is_empty() {
            return Err(DirectoryError::InvalidCredentials);
        }
        let person = self.find(bind_password, username)?;
        if person.disabled {
            return Err(DirectoryError::Disabled);
        }
        if person.password != password {
            return Err(DirectoryError::InvalidCredentials);
        }
        Ok(account_of(&person))
    }

    async fn lookup(
        &self,
        _config: &DirectoryConfig,
        bind_password: &str,
        username: &str,
    ) -> Result<DirectoryAccount, DirectoryError> {
        self.find(bind_password, username).map(|p| account_of(&p))
    }

    async fn probe(
        &self,
        _config: &DirectoryConfig,
        bind_password: &str,
    ) -> Result<(), DirectoryError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(DirectoryError::Unreachable("timed out".into()));
        }
        if bind_password != SERVICE_PASSWORD {
            return Err(DirectoryError::ServiceBind(
                "wrong bind DN or password".into(),
            ));
        }
        Ok(())
    }
}

struct Rig {
    h: AccountsHandler,
    state: Arc<RwLock<AppState>>,
    fake: Arc<FakeDirectory>,
    dir: std::path::PathBuf,
    now: Arc<AtomicU64>,
}

fn settings() -> Value {
    json!({
        "enabled": true,
        "label": "Example AD",
        "url": "ldaps://dc.example.com",
        "base_dn": "DC=example,DC=com",
        "bind_dn": "CN=svc-nw,OU=Service,DC=example,DC=com",
        "bind_password": SERVICE_PASSWORD,
        "mappings": [
            {"group": "Guards", "role": "viewer", "cameras": ["cam-1"]},
            {"group": "Night Guards", "role": "viewer", "cameras": ["cam-2"]},
            {"group": "CN=Supervisors,OU=Groups,DC=example,DC=com", "role": "operator"},
            {"group": "Admins", "role": "admin", "cameras": ["cam-9"]},
        ],
    })
}

impl Rig {
    /// Local admin "root" (and operator "ann"), sign-in on, directory
    /// sign-in on with the fake directory's people.
    async fn new() -> Self {
        let rig = Self::without_directory().await;
        rig.call("accounts.set_directory", json!({"directory": settings()}))
            .await
            .unwrap();
        rig
    }

    async fn without_directory() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-directory-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            dir.join("config.json"),
            HwAccelKind::Software,
        )));
        let fake = Arc::new(FakeDirectory::default());
        fake.add("ann", &["Guards"], false);
        fake.add("dana", &["Admins"], false);
        fake.add("bob", &["Guards"], true);
        fake.add("carl", &["Cleaners"], false);
        let now = Arc::new(AtomicU64::new(T0));
        let clock = Arc::clone(&now);
        let h = AccountsHandler::new(Arc::clone(&state))
            .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
            .with_directory_client(Arc::clone(&fake) as Arc<dyn DirectoryClient>);
        let rig = Self {
            h,
            state,
            fake,
            dir,
            now,
        };
        for (name, role) in [("root", "admin"), ("ann", "operator")] {
            rig.call(
                "accounts.set_user",
                json!({"username": name, "role": role, "password": format!("{name}-local-pw")}),
            )
            .await
            .unwrap();
        }
        rig.call("accounts.set_enabled", json!({"enabled": true}))
            .await
            .unwrap();
        rig
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.h.dispatch(method, &params).await
    }

    async fn directory_login(&self, name: &str, password: &str) -> Result<Value, RpcError> {
        self.call(
            "auth.login",
            json!({"username": name, "password": password, "auth_source": "directory", "two_step": true}),
        )
        .await
    }

    async fn sign_in(&self, login: &str) -> String {
        let reply = self
            .directory_login(login, &format!("{login}-directory-pw"))
            .await
            .unwrap();
        reply["token"].as_str().unwrap().to_owned()
    }

    async fn status(&self, token: &str) -> Value {
        self.call("auth.status", json!({"token": token}))
            .await
            .unwrap()
    }

    async fn audit(&self, action: &str) -> Vec<crate::audit::AuditRecord> {
        let (audit, db) = {
            let st = self.state.read().await;
            (Arc::clone(&st.audit), Arc::clone(&st.db))
        };
        audit.flush().await;
        let conn = db.lock().unwrap();
        crate::audit::store::list(
            &conn,
            &crate::audit::store::Filter {
                from_ms: None,
                to_ms: None,
                actor: None,
                action: Some(action.to_owned()),
                text: None,
                before_id: None,
                limit: 100,
            },
        )
        .unwrap()
    }

    fn saved(&self) -> String {
        std::fs::read_to_string(self.dir.join("config.json")).unwrap_or_default()
    }

    fn done(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn totp(secret: &[u8], at: u64) -> String {
    totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 0, 30, secret.to_vec())
        .unwrap()
        .generate(at)
}

#[tokio::test]
async fn a_directory_user_is_made_at_first_sign_in_and_kept_apart() {
    let rig = Rig::new().await;
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    let user = &reply["user"];
    assert_eq!(user["username"], "directory:ann");
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["cameras"], json!(["cam-1"]));
    assert_eq!(user["source"], "directory");
    let token = reply["token"].as_str().unwrap();
    assert_eq!(rig.status(token).await["user"]["username"], "directory:ann");

    // The local "ann" is untouched and still signs in on her own.
    let local = rig
        .call(
            "auth.login",
            json!({"username": "ann", "password": "ann-local-pw"}),
        )
        .await
        .unwrap();
    assert_eq!(local["user"]["username"], "ann");
    assert_eq!(local["user"]["role"], "operator");
    assert_eq!(local["user"]["source"], "local");
    // A directory password does not open the local account, nor the reverse.
    let e = rig
        .call(
            "auth.login",
            json!({"username": "ann", "password": "ann-directory-pw", "auth_source": "local"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.message, "wrong user name or password");
    let e = rig
        .directory_login("ann", "ann-local-pw")
        .await
        .unwrap_err();
    assert_eq!(e.message, "wrong user name or password");

    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["users"].as_array().unwrap().len(), 2);
    assert_eq!(view["directory_users"][0]["username"], "directory:ann");
    assert_eq!(view["directory_users"][0]["source"], "directory");
    // Nobody can make or change a local user with a directory name.
    let e = rig
        .call(
            "accounts.set_user",
            json!({"username": "directory:ann", "role": "admin", "password": "long-enough-1"}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("directory:ann"), "{}", e.message);
    // No directory password anywhere it is kept or shown.
    let saved = rig.saved();
    assert!(saved.contains("directory:ann"));
    for secret in ["ann-directory-pw", SERVICE_PASSWORD] {
        assert!(!saved.contains(secret));
        assert!(!view.to_string().contains(secret));
    }
    rig.done();
}

#[tokio::test]
async fn a_principal_name_signs_in_as_the_same_user() {
    let rig = Rig::new().await;
    rig.sign_in("ann").await;
    let reply = rig
        .directory_login("Ann@Example.com", "ann-directory-pw")
        .await
        .unwrap();
    assert_eq!(reply["user"]["username"], "directory:ann");
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["directory_users"].as_array().unwrap().len(), 1);
    rig.done();
}

#[tokio::test]
async fn groups_give_the_highest_role_and_are_read_at_every_sign_in() {
    let rig = Rig::new().await;
    rig.fake.set_groups("ann", &["Guards", "Night Guards"]);
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    assert_eq!(reply["user"]["role"], "viewer");
    assert_eq!(reply["user"]["cameras"], json!(["cam-1", "cam-2"]));

    rig.fake.set_groups("ann", &["Guards", "Supervisors"]);
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    assert_eq!(reply["user"]["role"], "operator");
    assert_eq!(
        reply["user"]["cameras"],
        json!([]),
        "a mapping with no cameras: all"
    );

    rig.fake.set_groups("ann", &["Guards", "Admins"]);
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    assert_eq!(reply["user"]["role"], "admin");
    assert_eq!(
        reply["user"]["cameras"],
        json!([]),
        "admins have every camera"
    );
    let st = rig.state.read().await;
    let user = st.config.accounts.directory_user("directory:ann").unwrap();
    assert_eq!(user.role, Role::Admin);
    drop(st);
    rig.done();
}

#[tokio::test]
async fn every_refusal_looks_the_same_and_counts_toward_the_lockout() {
    let rig = Rig::new().await;
    for (name, password, reason) in [
        ("carl", "carl-directory-pw", "no_mapped_group"),
        ("ann", "wrong-password", "wrong_password"),
        ("nobody", "whatever-1", "unknown_user"),
        ("bob", "bob-directory-pw", "account_disabled"),
    ] {
        let e = rig.directory_login(name, password).await.unwrap_err();
        assert_eq!(e.message, "wrong user name or password", "{name}");
        let failed = rig.audit("sign_in_failed").await;
        let entry = &failed[0];
        assert_eq!(entry.target, format!("directory:{name}"));
        let details: Value = serde_json::from_str(&entry.details).unwrap();
        assert_eq!(details, json!({"method": "ldap", "reason": reason}));
        assert!(!entry.details.contains(password));
    }
    // Four refusals of names never signed in here share one counter: the
    // fifth is refused without asking the directory.
    let e = rig.directory_login("eve", "whatever-1").await.unwrap_err();
    assert_eq!(e.message, "wrong user name or password");
    let asked = rig.fake.asked().len();
    let e = rig.directory_login("eve", "whatever-1").await.unwrap_err();
    assert!(
        e.message.starts_with(accounts::LOCKED_OUT_PREFIX),
        "{}",
        e.message
    );
    assert_eq!(rig.fake.asked().len(), asked);
    // The local admin is not locked out by any of it.
    let root = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
    assert_eq!(root["user"]["role"], "admin");
    rig.done();
}

#[tokio::test]
async fn an_empty_password_never_reaches_the_directory() {
    let rig = Rig::new().await;
    let e = rig.directory_login("ann", "").await.unwrap_err();
    assert_eq!(e.message, "wrong user name or password");
    assert!(rig.fake.asked().is_empty());
    let details: Value =
        serde_json::from_str(&rig.audit("sign_in_failed").await[0].details).unwrap();
    assert_eq!(details["reason"], "empty_password");
    rig.done();
}

#[tokio::test]
async fn an_unreachable_directory_leaves_local_admins_working() {
    let rig = Rig::new().await;
    rig.fake.down.store(true, Ordering::SeqCst);
    for _ in 0..8 {
        let e = rig
            .directory_login("ann", "ann-directory-pw")
            .await
            .unwrap_err();
        assert!(e.message.contains("not available"), "{}", e.message);
    }
    // Not counted against the user: they sign in once it is back.
    rig.fake.down.store(false, Ordering::SeqCst);
    rig.sign_in("ann").await;
    rig.fake.down.store(true, Ordering::SeqCst);
    let root = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
    assert_eq!(root["user"]["username"], "root");
    // `auto` (older clients) goes to the local account of that name.
    let auto = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw", "auth_source": "auto"}),
        )
        .await
        .unwrap();
    assert_eq!(auto["user"]["source"], "local");
    rig.done();
}

#[tokio::test]
async fn a_local_admin_is_needed_while_directory_sign_in_is_on() {
    let rig = Rig::new().await;
    let e = rig
        .call("accounts.remove_user", json!({"username": "root"}))
        .await
        .unwrap_err();
    assert!(e.message.contains("admin"), "{}", e.message);
    let e = rig
        .call(
            "accounts.set_user",
            json!({"username": "root", "role": "operator"}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("admin"), "{}", e.message);

    // Sign-in off and nobody local: directory sign-in cannot be turned on.
    let bare = Rig::without_directory().await;
    bare.call("accounts.set_enabled", json!({"enabled": false}))
        .await
        .unwrap();
    for name in ["ann", "root"] {
        bare.call("accounts.remove_user", json!({"username": name}))
            .await
            .unwrap();
    }
    let e = bare
        .call("accounts.set_directory", json!({"directory": settings()}))
        .await
        .unwrap_err();
    assert!(e.message.contains("local admin"), "{}", e.message);
    bare.done();
    rig.done();
}

#[tokio::test]
async fn a_directory_user_with_two_step_gives_a_code_unless_the_directory_is_trusted() {
    let rig = Rig::new().await;
    let token = rig.sign_in("ann").await;
    // Set up with the directory password.
    let e = rig
        .call(
            "auth.two_step_begin",
            json!({"token": token, "password": "wrong-password"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.message, "The password is wrong");
    let begun = rig
        .call(
            "auth.two_step_begin",
            json!({"token": token, "password": "ann-directory-pw"}),
        )
        .await
        .unwrap();
    let base32 = begun["secret"].as_str().unwrap();
    let secret = base32::decode(base32::Alphabet::Rfc4648 { padding: false }, base32).unwrap();
    let now = rig.now.load(Ordering::SeqCst);
    rig.call(
        "auth.two_step_confirm",
        json!({"token": token, "code": totp(&secret, now)}),
    )
    .await
    .unwrap();
    rig.now.fetch_add(30, Ordering::SeqCst);

    // The password alone no longer signs in.
    let e = rig
        .call(
            "auth.login",
            json!({"username": "ann", "password": "ann-directory-pw", "auth_source": "directory"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, TWO_STEP_REQUIRED);
    let signed_in_before = rig.audit("sign_in_ok").await.len();
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    assert!(reply.get("token").is_none());
    // Not signed in yet: no entry until the code is checked.
    assert_eq!(rig.audit("sign_in_ok").await.len(), signed_in_before);
    let challenge = reply["two_step"]["challenge"].as_str().unwrap();
    let now = rig.now.load(Ordering::SeqCst);
    let code = totp(&secret, now);
    let signed_in = rig
        .call(
            "auth.login_code",
            json!({"challenge": challenge, "code": code}),
        )
        .await
        .unwrap();
    assert_eq!(signed_in["user"]["username"], "directory:ann");
    assert_eq!(signed_in["user"]["two_step"], true);
    // One sign-in, from the code step, with the directory's method.
    let ok = rig.audit("sign_in_ok").await;
    assert_eq!(ok.len(), signed_in_before + 1);
    assert_eq!(
        (ok[0].actor.as_str(), ok[0].target.as_str()),
        ("directory:ann", "directory:ann")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&ok[0].details).unwrap(),
        json!({"method": "ldap", "second_step": true})
    );
    assert!(!ok[0].details.contains(challenge) && !ok[0].details.contains(&code));
    // The secret is sealed: neither it nor the code is in the settings file.
    assert!(!rig.saved().contains(base32));

    // Trusting the directory's own checks: no code is asked of anyone from
    // the directory, and they cannot turn it on here.
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"trust_directory_mfa": true}}),
    )
    .await
    .unwrap();
    let reply = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap();
    assert!(reply["token"].is_string(), "{reply}");
    let dana = rig.sign_in("dana").await;
    let e = rig
        .call(
            "auth.two_step_begin",
            json!({"token": dana, "password": "dana-directory-pw"}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("trusts your directory"), "{}", e.message);
    // An admin resets a directory user's two-step sign-in by name.
    rig.call(
        "accounts.reset_two_step",
        json!({"username": "directory:ann"}),
    )
    .await
    .unwrap();
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["directory_users"][0]["two_step"], false);
    rig.done();
}

#[tokio::test]
async fn directory_users_change_their_password_in_the_directory() {
    let rig = Rig::new().await;
    let token = rig.sign_in("ann").await;
    let e = rig
        .call(
            "auth.change_password",
            json!({"token": token, "current": "ann-directory-pw", "new": "another-password-1"}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("in the directory"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn the_service_password_is_sealed_and_never_shown() {
    let rig = Rig::new().await;
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["directory"]["has_bind_password"], true);
    assert!(view["directory"].get("bind_password").is_none());
    assert!(!view.to_string().contains(SERVICE_PASSWORD));
    let saved = rig.saved();
    assert!(saved.contains("bind_password"), "kept, sealed");
    assert!(!saved.contains(SERVICE_PASSWORD));
    assert!(rig.dir.join("accounts").join("directory.key").exists());

    // Other fields change without it; another server needs it again.
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"label": "Head office", "nested_groups": true}}),
    )
    .await
    .unwrap();
    let e = rig
        .call(
            "accounts.set_directory",
            json!({"directory": {"url": "ldaps://elsewhere.example.net"}}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("password again"), "{}", e.message);
    let e = rig
        .call(
            "accounts.set_directory",
            json!({"directory": {"bind_dn": "CN=other,DC=example,DC=com"}}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("password again"), "{}", e.message);
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"url": "ldaps://elsewhere.example.net", "bind_password": SERVICE_PASSWORD}}),
    )
    .await
    .unwrap();

    // The audit log names the fields changed, never a password.
    let changes = rig.audit("directory_settings_changed").await;
    assert!(changes.len() >= 3);
    for entry in &changes {
        assert!(!entry.details.contains(SERVICE_PASSWORD));
        assert!(!entry.details.contains("svc-nw"));
    }
    let details: Value = serde_json::from_str(&changes[0].details).unwrap();
    assert_eq!(details["changed"], json!(["bind_password", "url"]));
    rig.done();
}

#[tokio::test]
async fn unencrypted_ldap_needs_an_explicit_choice() {
    let rig = Rig::new().await;
    let plain = json!({"url": "ldap://dc.example.com", "bind_password": SERVICE_PASSWORD});
    let e = rig
        .call("accounts.set_directory", json!({"directory": plain}))
        .await
        .unwrap_err();
    assert!(e.message.contains("not encrypted"), "{}", e.message);
    let starttls = json!({"url": "ldap://dc.example.com", "starttls": true, "bind_password": SERVICE_PASSWORD});
    rig.call("accounts.set_directory", json!({"directory": starttls}))
        .await
        .unwrap();
    let allowed =
        json!({"starttls": false, "allow_insecure_ldap": true, "bind_password": SERVICE_PASSWORD});
    rig.call("accounts.set_directory", json!({"directory": allowed}))
        .await
        .unwrap();
    rig.done();
}

#[tokio::test]
async fn the_sign_in_card_learns_only_whether_and_what_it_is_called() {
    let rig = Rig::new().await;
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(
        status["directory"],
        json!({"enabled": true, "label": "Example AD", "local_fallback": true})
    );
    let text = status.to_string();
    for private in ["dc.example.com", "DC=example", "svc-nw", "Guards", "bind"] {
        assert!(!text.contains(private), "{private}");
    }
    // Off: unchanged for local sign-in.
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"enabled": false}}),
    )
    .await
    .unwrap();
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(
        status["directory"],
        json!({"enabled": false, "local_fallback": true})
    );
    let e = rig
        .directory_login("ann", "ann-directory-pw")
        .await
        .unwrap_err();
    assert!(e.message.contains("not turned on"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn a_test_shows_what_the_directory_says_without_signing_in() {
    let rig = Rig::new().await;
    let probe = rig
        .call("accounts.test_directory", json!({}))
        .await
        .unwrap();
    assert_eq!(probe, json!({"ok": true}));
    let found = rig
        .call("accounts.test_directory", json!({"username": "ann"}))
        .await
        .unwrap();
    assert_eq!(found["ok"], true);
    assert_eq!(found["user"]["dn"], "CN=ann,OU=People,DC=example,DC=com");
    assert_eq!(found["user"]["groups"], json!([group("Guards")]));
    assert_eq!(found["user"]["role"], "viewer");
    assert!(found.get("token").is_none());
    let unmapped = rig
        .call("accounts.test_directory", json!({"username": "carl"}))
        .await
        .unwrap();
    assert_eq!(unmapped["user"]["role"], Value::Null);
    let missing = rig
        .call("accounts.test_directory", json!({"username": "nobody"}))
        .await
        .unwrap();
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["reason"], "unknown_user");
    // Unsaved settings with a wrong service password: said, not saved.
    let wrong = rig
        .call(
            "accounts.test_directory",
            json!({"directory": {"bind_password": "not-it"}}),
        )
        .await
        .unwrap();
    assert_eq!(wrong["ok"], false);
    assert_eq!(wrong["reason"], "service_account_refused");
    assert!(!wrong.to_string().contains("not-it"));
    // Another server needs the password typed in.
    let e = rig
        .call(
            "accounts.test_directory",
            json!({"directory": {"url": "ldaps://elsewhere.example.net"}}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("password again"), "{}", e.message);
    assert!(rig.directory_login("ann", "ann-directory-pw").await.is_ok());
    let st = rig.state.read().await;
    assert_eq!(st.config.accounts.directory.url, "ldaps://dc.example.com");
    drop(st);
    rig.done();
}

#[tokio::test]
async fn re_checks_end_or_update_sessions_as_the_directory_says() {
    let rig = Rig::new().await;
    let ann = rig.sign_in("ann").await;
    let dana = rig.sign_in("dana").await;
    let carl_like = rig.sign_in("ann").await;
    let fake: &dyn DirectoryClient = rig.fake.as_ref();
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);

    // Not due yet: nobody is asked.
    assert!(recheck::recheck_due(&rig.state, fake, at(5))
        .await
        .is_empty());

    // Ann is promoted; Dana is turned off in the directory.
    rig.fake.set_groups("ann", &["Supervisors"]);
    rig.fake.set_disabled("dana");
    let mut outcomes = recheck::recheck_due(&rig.state, fake, at(16)).await;
    outcomes.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        outcomes,
        vec![
            (
                "directory:ann".to_owned(),
                Outcome::Updated(dir::Grant {
                    role: Role::Operator,
                    cameras: Vec::new()
                })
            ),
            (
                "directory:dana".to_owned(),
                Outcome::Revoked("account_disabled")
            ),
        ]
    );
    assert_eq!(rig.status(&ann).await["user"]["role"], "operator");
    assert_eq!(rig.status(&carl_like).await["user"]["role"], "operator");
    assert!(rig.status(&dana).await["user"].is_null());
    let revoked = rig.audit("directory_session_revoked").await;
    assert_eq!(revoked[0].target, "directory:dana");
    assert!(revoked[0].details.contains("account_disabled"));

    // Out of every mapped group, or deleted: ended at the next check.
    rig.fake.set_groups("ann", &["Cleaners"]);
    let outcomes = recheck::recheck_due(&rig.state, fake, at(32)).await;
    assert_eq!(
        outcomes,
        vec![(
            "directory:ann".to_owned(),
            Outcome::Revoked("no_mapped_group")
        )]
    );
    assert!(rig.status(&ann).await["user"].is_null());
    assert!(rig.status(&carl_like).await["user"].is_null());

    rig.fake.set_groups("ann", &["Guards"]);
    let ann = rig.sign_in("ann").await;
    rig.fake.remove("ann");
    let outcomes = recheck::recheck_due(
        &rig.state,
        fake,
        Instant::now() + Duration::from_secs(16 * 60),
    )
    .await;
    assert_eq!(
        outcomes,
        vec![("directory:ann".to_owned(), Outcome::Revoked("unknown_user"))]
    );
    assert!(rig.status(&ann).await["user"].is_null());
    rig.done();
}

#[tokio::test]
async fn an_unreachable_directory_ends_sessions_only_after_three_intervals() {
    let rig = Rig::new().await;
    let ann = rig.sign_in("ann").await;
    let root = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
    let root = root["token"].as_str().unwrap().to_owned();
    let fake: &dyn DirectoryClient = rig.fake.as_ref();
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    rig.fake.down.store(true, Ordering::SeqCst);
    for minutes in [16, 31] {
        let outcomes = recheck::recheck_due(&rig.state, fake, at(minutes)).await;
        assert_eq!(
            outcomes,
            vec![("directory:ann".to_owned(), Outcome::Unreachable)]
        );
        assert_eq!(rig.status(&ann).await["user"]["username"], "directory:ann");
    }
    let outcomes = recheck::recheck_due(&rig.state, fake, at(46)).await;
    assert_eq!(
        outcomes,
        vec![(
            "directory:ann".to_owned(),
            Outcome::Revoked("directory_unreachable")
        )]
    );
    assert!(rig.status(&ann).await["user"].is_null());
    // Local sessions are never touched.
    assert_eq!(rig.status(&root).await["user"]["username"], "root");

    // Back within the limit: kept, and the limit starts again.
    rig.fake.down.store(false, Ordering::SeqCst);
    let ann = rig.sign_in("ann").await;
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    rig.fake.down.store(true, Ordering::SeqCst);
    recheck::recheck_due(&rig.state, fake, at(16)).await;
    rig.fake.down.store(false, Ordering::SeqCst);
    let outcomes = recheck::recheck_due(&rig.state, fake, at(31)).await;
    assert_eq!(outcomes, vec![("directory:ann".to_owned(), Outcome::Kept)]);
    rig.fake.down.store(true, Ordering::SeqCst);
    for minutes in [46, 61] {
        let outcomes = recheck::recheck_due(&rig.state, fake, at(minutes)).await;
        assert_eq!(
            outcomes,
            vec![("directory:ann".to_owned(), Outcome::Unreachable)]
        );
    }
    assert_eq!(rig.status(&ann).await["user"]["username"], "directory:ann");
    rig.done();
}

#[tokio::test]
async fn turning_directory_sign_in_off_ends_directory_sessions() {
    let rig = Rig::new().await;
    let ann = rig.sign_in("ann").await;
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"enabled": false}}),
    )
    .await
    .unwrap();
    assert!(rig.status(&ann).await["user"].is_null());
    // On again: the old token stays ended.
    rig.call(
        "accounts.set_directory",
        json!({"directory": {"enabled": true}}),
    )
    .await
    .unwrap();
    assert!(rig.status(&ann).await["user"].is_null());
    rig.done();
}

#[tokio::test]
async fn a_removed_directory_user_is_signed_out_and_made_again_later() {
    let rig = Rig::new().await;
    let ann = rig.sign_in("ann").await;
    rig.call("accounts.remove_user", json!({"username": "directory:ann"}))
        .await
        .unwrap();
    assert!(rig.status(&ann).await["user"].is_null());
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["directory_users"], json!([]));
    rig.sign_in("ann").await;
    rig.done();
}

#[test]
fn the_oldest_idle_directory_user_makes_room() {
    let mut accounts = AccountsConfig::default();
    let grant = dir::Grant {
        role: Role::Viewer,
        cameras: Vec::new(),
    };
    let person = |login: &str| DirectoryAccount {
        dn: format!("CN={login}"),
        login: login.to_owned(),
        groups: Vec::new(),
        disabled: false,
    };
    for n in 0..dir::MAX_DIRECTORY_USERS {
        let name = format!("directory:u{n}");
        remember(&mut accounts, &name, &person(&format!("u{n}")), &grant, &[]).unwrap();
    }
    // u0 is signed in, u1 has two-step sign-in: u2 goes.
    accounts.directory_users[1].two_step = Some(crate::accounts::two_step::TwoStep {
        secret: crate::accounts::two_step::SealedSecret {
            v: 1,
            key_id: "00".into(),
            nonce: "00".into(),
            data: "00".into(),
        },
        last_step: 0,
        recovery: Vec::new(),
    });
    remember(
        &mut accounts,
        "directory:new",
        &person("new"),
        &grant,
        &["directory:u0".to_owned()],
    )
    .unwrap();
    assert_eq!(accounts.directory_users.len(), dir::MAX_DIRECTORY_USERS);
    assert!(accounts.directory_user("directory:u0").is_some());
    assert!(accounts.directory_user("directory:u1").is_some());
    assert!(accounts.directory_user("directory:u2").is_none());
    assert!(accounts.directory_user("directory:new").is_some());
}
