//! Single sign-on through the accounts handler, against a mock provider on
//! HTTPS that signs real ID tokens, with the browser played by the test.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::super::AccountsHandler;
use super::{CHANGE_WITH_PROVIDER, ENTER_AGAIN, SIGN_IN_AGAIN};
use crate::accounts::directory::Grant;
use crate::accounts::oidc::jwt::testing::TestKey;
use crate::accounts::oidc::mock::{MockProvider, CLIENT_ID};
use crate::accounts::oidc::provider::OidcClient;
use crate::accounts::oidc::recheck::{self, Outcome};
use crate::accounts::Role;
use crate::app_state::AppState;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use nw_core::ipc::RpcError;
use std::sync::Arc;
use tokio::sync::RwLock;

const T0: u64 = 1_700_000_000;
const CLIENT_SECRET: &str = "client-secret-for-tests-1";

struct Rig {
    h: AccountsHandler,
    state: Arc<RwLock<AppState>>,
    idp: MockProvider,
    dir: std::path::PathBuf,
    now: Arc<AtomicU64>,
}

fn settings(idp: &MockProvider) -> Value {
    json!({
        "enabled": true,
        "label": "Example IdP",
        "issuer": idp.issuer,
        "client_id": CLIENT_ID,
        "fingerprint": idp.fingerprint,
        "scopes": "openid profile email groups offline_access",
        "mappings": [
            {"group": "Guards", "role": "viewer", "cameras": ["cam-1"]},
            {"group": "Night Guards", "role": "viewer", "cameras": ["cam-2"]},
            {"group": "Supervisors", "role": "operator"},
            {"group": "Admins", "role": "admin", "cameras": ["cam-9"]},
        ],
    })
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

/// The claims of Ann, in `groups`.
fn ann(groups: &[&str]) -> Map<String, Value> {
    object(json!({
        "preferred_username": "ann",
        "name": "Ann Example",
        "email": "ann@example.com",
        "groups": groups,
    }))
}

impl Rig {
    /// Local admin "root" and operator "ann", sign-in on, single sign-on
    /// on with the mock provider (its certificate pinned).
    async fn new() -> Self {
        let rig = Self::without_sso().await;
        rig.call("accounts.oidc.set", json!({"oidc": settings(&rig.idp)}))
            .await
            .unwrap();
        rig
    }

    async fn without_sso() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-oidc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(RwLock::new(AppState::new(
            AppConfig::default(),
            dir.join("config.json"),
            HwAccelKind::Software,
        )));
        let now = Arc::new(AtomicU64::new(T0));
        let clock = Arc::clone(&now);
        let h = AccountsHandler::new(Arc::clone(&state))
            .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        let idp = MockProvider::start().await;
        idp.set(|b| b.claims = ann(&["Guards"]));
        let rig = Self {
            h,
            state,
            idp,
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

    async fn begin(&self) -> Value {
        self.call("auth.oidc_begin", json!({})).await.unwrap()
    }

    /// The browser opening `url` (the loopback callback).
    async fn browse(
        url: &str,
    ) -> Result<(u16, String, reqwest::header::HeaderMap), reqwest::Error> {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(url).send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        Ok((status, response.text().await?, headers))
    }

    async fn poll(&self, flow_id: &str) -> Value {
        self.call("auth.oidc_poll", json!({"flow_id": flow_id}))
            .await
            .unwrap()
    }

    /// Poll until the sign-in has finished.
    async fn outcome(&self, flow_id: &str) -> Value {
        for _ in 0..500 {
            let polled = self.poll(flow_id).await;
            if polled["status"] != "pending" {
                return polled;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the sign-in never finished");
    }

    /// A whole sign-in in the browser: its final poll, and the page the
    /// browser was shown.
    async fn sso(&self) -> (Value, String) {
        let begun = self.begin().await;
        let back = self.idp.authorize(begun["authorize_url"].as_str().unwrap());
        let (_, page, _) = Self::browse(&back).await.unwrap();
        (self.outcome(begun["flow_id"].as_str().unwrap()).await, page)
    }

    /// Sign in with the provider's current answer; the session token.
    async fn sign_in(&self) -> String {
        let (done, _) = self.sso().await;
        assert_eq!(done["status"], "complete", "{done}");
        done["token"].as_str().unwrap().to_owned()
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

    async fn recheck(&self, client: &OidcClient, at: Instant) -> Vec<(String, Outcome)> {
        recheck::recheck_due(&self.state, client, at).await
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
async fn a_provider_user_signs_in_through_the_browser() {
    let rig = Rig::new().await;
    let begun = rig.begin().await;
    let flow_id = begun["flow_id"].as_str().unwrap();
    assert_eq!(begun["expires_in_secs"], 600);
    assert_eq!(begun["label"], "Example IdP");
    let authorize = url::Url::parse(begun["authorize_url"].as_str().unwrap()).unwrap();
    assert!(authorize
        .as_str()
        .starts_with(&format!("{}/authorize?", rig.idp.issuer)));
    let query: std::collections::HashMap<String, String> =
        authorize.query_pairs().into_owned().collect();
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["scope"], "openid profile email groups offline_access");
    assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(query["redirect_uri"].ends_with("/callback"));
    assert!(query["state"].len() >= 43 && query["nonce"].len() >= 43);
    assert!(!query.contains_key("code_verifier"));
    assert_eq!(rig.poll(flow_id).await["status"], "pending");

    let back = rig.idp.authorize(authorize.as_str());
    let (status, page, headers) = Rig::browse(&back).await.unwrap();
    assert_eq!(status, 200);
    assert!(page.contains("signed in to NeuroWatch"), "{page}");
    // A page with nothing to fetch or run.
    assert!(!page.contains("<script") && !page.contains("http"));
    assert!(headers["content-security-policy"]
        .to_str()
        .unwrap()
        .starts_with("default-src 'none'"));
    assert_eq!(headers["cache-control"], "no-store");

    let done = rig.poll(flow_id).await;
    assert_eq!(done["status"], "complete", "{done}");
    let user = &done["user"];
    assert_eq!(user["username"], "oidc:ann");
    assert_eq!(user["source"], "oidc");
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["cameras"], json!(["cam-1"]));
    // The answer is given once.
    assert_ne!(rig.poll(flow_id).await["status"], "complete");
    let token = done["token"].as_str().unwrap();
    assert_eq!(rig.status(token).await["user"]["username"], "oidc:ann");

    // The code went back with the PKCE verifier and the same redirect.
    let sent = rig.idp.token_requests();
    assert_eq!(sent[0]["grant_type"], "authorization_code");
    assert_eq!(sent[0]["redirect_uri"], query["redirect_uri"]);
    assert!(sent[0]["code_verifier"].len() >= 43);
    assert!(!sent[0].contains_key("client_secret"), "a public client");

    // Kept apart from the local "ann", bound to the provider's subject.
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["oidc_users"][0]["username"], "oidc:ann");
    assert_eq!(view["oidc_users"][0]["display_name"], "Ann Example");
    assert_eq!(view["oidc_users"][0]["source"], "oidc");
    assert!(rig.saved().contains("sub-ann-0001"));
    // No token is ever saved.
    assert!(!rig.saved().contains("access-") && !rig.saved().contains("refresh-"));

    let ok = rig.audit("sign_in_ok").await;
    assert_eq!(ok[0].target, "oidc:ann");
    assert!(
        ok[0].details.contains("\"method\":\"oidc\""),
        "{}",
        ok[0].details
    );
    assert!(!ok[0].details.contains("access-"));
    rig.done();
}

#[tokio::test]
async fn groups_give_the_highest_role_and_are_read_at_every_sign_in() {
    let rig = Rig::new().await;
    rig.idp.set(|b| b.claims = ann(&["Guards", "Night Guards"]));
    let token = rig.sign_in().await;
    let user = rig.status(&token).await["user"].clone();
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["cameras"], json!(["cam-1", "cam-2"]));

    rig.idp.set(|b| b.claims = ann(&["Guards", "supervisors"]));
    let token = rig.sign_in().await;
    assert_eq!(rig.status(&token).await["user"]["role"], "operator");

    // Comma- or space-separated text works too, and an admin sees all.
    rig.idp.set(|b| {
        b.claims = ann(&[]);
        b.claims.insert("groups".into(), json!("Guards, Admins"));
    });
    let token = rig.sign_in().await;
    let user = rig.status(&token).await["user"].clone();
    assert_eq!(user["role"], "admin");
    assert_eq!(user["cameras"], json!([]));

    // Still one record: the same person.
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["oidc_users"].as_array().unwrap().len(), 1);
    rig.done();
}

#[tokio::test]
async fn a_user_in_no_mapped_group_is_refused() {
    let rig = Rig::new().await;
    rig.idp.set(|b| b.claims = ann(&["Cleaners"]));
    let (done, page) = rig.sso().await;
    assert_eq!(done["status"], "failed");
    assert!(done.get("token").is_none());
    let error = done["error"].as_str().unwrap();
    assert!(
        error.contains("not allowed to use this recorder"),
        "{error}"
    );
    assert!(page.contains("not allowed to use this recorder"));
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["oidc_users"], json!([]));
    let failed = rig.audit("sign_in_failed").await;
    assert_eq!(failed[0].target, "oidc:ann");
    assert!(failed[0].details.contains("no_mapped_group"));
    rig.done();
}

#[tokio::test]
async fn only_the_callback_with_the_right_state_goes_on() {
    let rig = Rig::new().await;
    let begun = rig.begin().await;
    let flow_id = begun["flow_id"].as_str().unwrap();
    let back = rig.idp.authorize(begun["authorize_url"].as_str().unwrap());
    let mut forged = url::Url::parse(&back).unwrap();
    let code: String = forged
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    forged
        .query_pairs_mut()
        .clear()
        .append_pair("code", &code)
        .append_pair("state", "forged-state");
    let (status, page, _) = Rig::browse(forged.as_str()).await.unwrap();
    assert_eq!(status, 400);
    assert!(page.contains("out of date"), "{page}");
    // Other paths are not the callback.
    let other = back.replace("/callback", "/favicon.ico");
    let (status, _, _) = Rig::browse(&other).await.unwrap();
    assert_eq!(status, 404);
    assert_eq!(rig.poll(flow_id).await["status"], "pending");
    // The real one still signs in, once.
    let (status, _, _) = Rig::browse(&back).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(rig.poll(flow_id).await["status"], "complete");
    assert!(
        Rig::browse(&back).await.is_err() || {
            let (status, _, _) = Rig::browse(&back).await.unwrap();
            status != 200
        }
    );
    rig.done();
}

#[tokio::test]
async fn a_refusal_at_the_provider_is_shown_escaped() {
    let rig = Rig::new().await;
    let begun = rig.begin().await;
    let back = rig.idp.authorize(begun["authorize_url"].as_str().unwrap());
    let state: String = url::Url::parse(&back)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let mut refused = url::Url::parse(&back).unwrap();
    refused
        .query_pairs_mut()
        .clear()
        .append_pair("error", "<script>alert(1)</script>")
        .append_pair("state", &state);
    let (status, page, _) = Rig::browse(refused.as_str()).await.unwrap();
    assert_eq!(status, 400);
    assert!(!page.contains("<script>"), "{page}");
    let done = rig.outcome(begun["flow_id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");

    let begun = rig.begin().await;
    let back = rig.idp.authorize(begun["authorize_url"].as_str().unwrap());
    let mut denied = url::Url::parse(&back).unwrap();
    let state: String = denied
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    denied
        .query_pairs_mut()
        .clear()
        .append_pair("error", "access_denied")
        .append_pair("state", &state);
    Rig::browse(denied.as_str()).await.unwrap();
    let done = rig.outcome(begun["flow_id"].as_str().unwrap()).await;
    assert!(done["error"]
        .as_str()
        .unwrap()
        .contains("cancelled or refused at Example IdP"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(failed
        .iter()
        .all(|f| f.details.contains("provider_refused")));
    rig.done();
}

#[tokio::test]
async fn id_tokens_that_fail_their_checks_are_refused() {
    let rig = Rig::new().await;
    type Breaker = fn(&mut crate::accounts::oidc::mock::Behaviour);
    let breakers: [(&str, Breaker); 7] = [
        ("wrong nonce", |b| b.wrong_nonce = true),
        ("expired", |b| b.expired = true),
        ("not yet valid", |b| b.not_yet_valid = true),
        ("another audience", |b| b.wrong_audience = true),
        ("another issuer", |b| b.wrong_issuer = true),
        ("bad signature", |b| b.bad_signature = true),
        // Signed with a key the provider does not publish.
        ("unknown key", |b| {
            b.key = TestKey::es256("unpublished");
            b.hide_key = true;
        }),
    ];
    for (what, breaker) in breakers {
        rig.idp.set(|b| *b = Default::default());
        rig.idp.set(|b| b.claims = ann(&["Admins"]));
        rig.idp.set(breaker);
        let (done, page) = rig.sso().await;
        assert_eq!(done["status"], "failed", "{what}: {done}");
        assert!(done.get("token").is_none(), "{what}");
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .contains("could not be verified"),
            "{what}: {done}"
        );
        assert!(page.contains("could not be verified"), "{what}");
    }
    let failed = rig.audit("sign_in_failed").await;
    assert_eq!(failed.len(), 7);
    assert!(failed
        .iter()
        .all(|f| f.details.contains("invalid_id_token")));
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["oidc_users"], json!([]));
    rig.done();
}

#[tokio::test]
async fn ecdsa_eddsa_and_pss_keys_sign_in_too() {
    let rig = Rig::new().await;
    for key in [
        TestKey::es256("ec-1"),
        TestKey::ed25519("ed-1"),
        TestKey::ps256("ps-1"),
    ] {
        rig.idp.set(|b| b.key = key);
        // A new key ID: the keys are fetched again.
        rig.h.oidc_client.forget();
        rig.sign_in().await;
    }
    rig.done();
}

#[tokio::test]
async fn groups_come_from_userinfo_when_the_id_token_has_none() {
    let rig = Rig::new().await;
    rig.idp.set(|b| {
        b.claims = object(json!({"preferred_username": "ann"}));
        b.userinfo = object(json!({"groups": ["Supervisors"], "email": "ann@example.com"}));
    });
    let token = rig.sign_in().await;
    let user = rig.status(&token).await["user"].clone();
    assert_eq!(user["role"], "operator");
    assert!(rig.idp.seen().iter().any(|p| p == "/userinfo"));

    // UserInfo about someone else is refused.
    rig.idp.set(|b| b.userinfo_other_subject = true);
    let (done, _) = rig.sso().await;
    assert_eq!(done["status"], "failed");

    // Without the fallback the groups are missing: refused.
    rig.idp.set(|b| b.userinfo_other_subject = false);
    rig.call(
        "accounts.oidc.set",
        json!({"oidc": {"userinfo_groups": false}}),
    )
    .await
    .unwrap();
    let (done, _) = rig.sso().await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"].as_str().unwrap().contains("not allowed"));

    // A custom groups claim, at a dotted path.
    rig.idp.set(|b| {
        b.claims = object(json!({
            "preferred_username": "ann",
            "realm_access": {"roles": ["Admins"]},
        }));
    });
    rig.call(
        "accounts.oidc.set",
        json!({"oidc": {"groups_claim": "realm_access.roles"}}),
    )
    .await
    .unwrap();
    let token = rig.sign_in().await;
    assert_eq!(rig.status(&token).await["user"]["role"], "admin");
    rig.done();
}

#[tokio::test]
async fn a_cancelled_sign_in_stops_listening_and_starts_no_session() {
    let rig = Rig::new().await;
    let begun = rig.begin().await;
    let flow_id = begun["flow_id"].as_str().unwrap();
    let back = rig.idp.authorize(begun["authorize_url"].as_str().unwrap());
    let cancelled = rig
        .call("auth.oidc_cancel", json!({"flow_id": flow_id}))
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(rig.poll(flow_id).await["status"], "cancelled");
    // The listener is gone.
    let mut closed = false;
    for _ in 0..100 {
        if Rig::browse(&back).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(closed);
    assert!(rig.idp.token_requests().is_empty());

    // An unknown or timed-out flow is just that.
    assert_eq!(rig.poll("no-such-flow").await["status"], "expired");
    let begun = rig.begin().await;
    rig.h.oidc_flows.expire_for_test();
    assert_eq!(
        rig.poll(begun["flow_id"].as_str().unwrap()).await["status"],
        "expired"
    );
    rig.done();
}

#[tokio::test]
async fn a_confidential_client_sends_its_secret_only_to_the_token_endpoint() {
    let rig = Rig::new().await;
    rig.idp
        .set(|b| b.client_secret = Some(CLIENT_SECRET.into()));
    let (done, _) = rig.sso().await;
    assert_eq!(done["status"], "failed");
    let failed = rig.audit("sign_in_failed").await;
    assert!(failed[0].details.contains("client_refused"));

    rig.call(
        "accounts.oidc.set",
        json!({"oidc": {"client_secret": CLIENT_SECRET}}),
    )
    .await
    .unwrap();
    rig.sign_in().await;
    // Sent with HTTP Basic (the provider lists it), never in the URL.
    let sent = rig.idp.token_requests();
    assert!(!sent.last().unwrap().contains_key("client_secret"));
    assert!(rig.idp.seen().iter().all(|p| !p.contains(CLIENT_SECRET)));
    rig.done();
}

#[tokio::test]
async fn settings_are_checked_and_the_client_secret_is_sealed_and_never_shown() {
    let rig = Rig::without_sso().await;
    let mut plain = settings(&rig.idp);
    plain["issuer"] = json!("http://idp.example.com");
    let e = rig
        .call("accounts.oidc.set", json!({"oidc": plain}))
        .await
        .unwrap_err();
    assert!(e.message.contains("https"), "{}", e.message);
    let mut unmapped = settings(&rig.idp);
    unmapped["mappings"] = json!([]);
    assert!(rig
        .call("accounts.oidc.set", json!({"oidc": unmapped}))
        .await
        .is_err());
    let mut both = settings(&rig.idp);
    both["ca_file"] = json!("ca.pem");
    assert!(rig
        .call("accounts.oidc.set", json!({"oidc": both}))
        .await
        .is_err());

    let mut confidential = settings(&rig.idp);
    confidential["client_secret"] = json!(CLIENT_SECRET);
    let saved = rig
        .call("accounts.oidc.set", json!({"oidc": confidential}))
        .await
        .unwrap();
    assert_eq!(saved["oidc"]["has_client_secret"], true);
    assert!(!saved.to_string().contains(CLIENT_SECRET));
    for view in [
        rig.call("accounts.oidc.get", json!({})).await.unwrap(),
        rig.call("accounts.get", json!({})).await.unwrap(),
    ] {
        assert!(!view.to_string().contains(CLIENT_SECRET));
        assert_eq!(view["oidc"]["redirect_uri"], "http://127.0.0.1/callback");
    }
    assert!(rig.saved().contains("\"oidc\""));
    assert!(!rig.saved().contains(CLIENT_SECRET));
    assert!(rig.dir.join("accounts").join("oidc.key").exists());

    // Saved again without it: kept. To another client: entered again.
    rig.call("accounts.oidc.set", json!({"oidc": {"label": "Okta"}}))
        .await
        .unwrap();
    let view = rig.call("accounts.oidc.get", json!({})).await.unwrap();
    assert_eq!(view["oidc"]["has_client_secret"], true);
    let e = rig
        .call(
            "accounts.oidc.set",
            json!({"oidc": {"client_id": "another"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.message, ENTER_AGAIN);
    let cleared = rig
        .call(
            "accounts.oidc.set",
            json!({"oidc": {"clear_client_secret": true}}),
        )
        .await
        .unwrap();
    assert_eq!(cleared["oidc"]["has_client_secret"], false);

    // The audit log names what changed, never the secret.
    let changes = rig.audit("oidc_settings_changed").await;
    assert!(changes.iter().all(|c| !c.details.contains(CLIENT_SECRET)));
    assert!(changes
        .iter()
        .any(|c| c.result == "ok" && c.details.contains("client_secret")));
    assert!(changes
        .iter()
        .any(|c| c.result == "ok" && c.details.contains("label")));
    assert!(changes.iter().any(|c| c.result == "failed"));
    rig.done();
}

#[tokio::test]
async fn a_local_admin_is_needed_while_single_sign_on_is_on() {
    let rig = Rig::without_sso().await;
    rig.call("accounts.set_enabled", json!({"enabled": false}))
        .await
        .unwrap();
    rig.call("accounts.remove_user", json!({"username": "root"}))
        .await
        .unwrap();
    let e = rig
        .call("accounts.oidc.set", json!({"oidc": settings(&rig.idp)}))
        .await
        .unwrap_err();
    assert!(e.message.contains("local admin"), "{}", e.message);
    rig.done();

    // On, a provider admin does not count: the last local admin stays.
    let rig = Rig::new().await;
    rig.idp.set(|b| b.claims = ann(&["Admins"]));
    rig.sign_in().await;
    let e = rig
        .call("accounts.remove_user", json!({"username": "root"}))
        .await
        .unwrap_err();
    assert!(e.message.contains("admin"), "{}", e.message);
    // And the local admin signs in while the provider is unreachable.
    rig.idp.set(|b| b.token_status = Some(503));
    let (done, _) = rig.sso().await;
    assert_eq!(done["status"], "failed");
    let root = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
    assert!(root["token"].is_string());
    rig.done();
}

#[tokio::test]
async fn the_sign_in_card_learns_only_whether_and_what_it_is_called() {
    let rig = Rig::without_sso().await;
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(status["oidc"], json!({"enabled": false}));
    let e = rig.call("auth.oidc_begin", json!({})).await.unwrap_err();
    assert!(e.message.contains("not turned on"));
    rig.call("accounts.oidc.set", json!({"oidc": settings(&rig.idp)}))
        .await
        .unwrap();
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(
        status["oidc"],
        json!({"enabled": true, "label": "Example IdP"})
    );
    assert!(!status.to_string().contains(&rig.idp.issuer));
    assert!(!status.to_string().contains(CLIENT_ID));
    // Sign-in itself off: the card hides it.
    rig.call("accounts.set_enabled", json!({"enabled": false}))
        .await
        .unwrap();
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(status["oidc"]["enabled"], false);
    rig.done();
}

#[tokio::test]
async fn an_unreachable_provider_is_said_plainly() {
    let rig = Rig::new().await;
    // Another certificate than the one pinned.
    rig.call(
        "accounts.oidc.set",
        json!({"oidc": {"fingerprint": "AA".repeat(32)}}),
    )
    .await
    .unwrap();
    let e = rig.call("auth.oidc_begin", json!({})).await.unwrap_err();
    assert!(
        e.message.contains("not available right now"),
        "{}",
        e.message
    );
    let failed = rig.audit("sign_in_failed").await;
    assert!(
        failed[0].details.contains("provider_tls"),
        "{}",
        failed[0].details
    );
    rig.done();
}

#[tokio::test]
async fn a_test_shows_what_the_provider_says_without_saving() {
    let rig = Rig::without_sso().await;
    let mut candidate = settings(&rig.idp);
    candidate["mappings"] = json!([]);
    let report = rig
        .call("accounts.oidc.test", json!({"oidc": candidate}))
        .await
        .unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["issuer"], rig.idp.issuer);
    assert_eq!(report["jwks_keys"], 1);
    assert_eq!(report["code_challenge_methods"], json!(["S256"]));
    assert_eq!(report["redirect_uri"], "http://127.0.0.1/callback");
    assert_eq!(report["warnings"], json!([]));
    assert!(rig.idp.token_requests().is_empty());
    // Nothing was saved.
    let view = rig.call("accounts.oidc.get", json!({})).await.unwrap();
    assert_eq!(view["oidc"]["issuer"], "");

    // Trusting the system's CAs only: the provider's CA is unknown.
    candidate["fingerprint"] = json!("");
    let report = rig
        .call("accounts.oidc.test", json!({"oidc": candidate}))
        .await
        .unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["reason"], "provider_tls", "{report}");

    // Its CA in a file: trusted, with the address checked.
    let ca_file = rig.dir.join("idp-ca.pem");
    std::fs::write(&ca_file, &rig.idp.ca_pem).unwrap();
    candidate["ca_file"] = json!(ca_file.to_string_lossy());
    candidate["scopes"] = json!("openid profile groups");
    let report = rig
        .call("accounts.oidc.test", json!({"oidc": candidate}))
        .await
        .unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert!(report["warnings"][0]
        .as_str()
        .unwrap()
        .contains("offline_access"));

    // A provider without S256 is not used.
    rig.idp.set(|b| b.no_s256 = true);
    let report = rig
        .call("accounts.oidc.test", json!({"oidc": candidate}))
        .await
        .unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert!(
        report["error"].as_str().unwrap().contains("S256"),
        "{report}"
    );
    rig.done();
}

#[tokio::test]
async fn the_provider_mfa_stands_for_the_local_code_when_trusted() {
    let rig = Rig::new().await;
    let token = rig.sign_in().await;
    // No password here: a fresh sign-in stands for it.
    let begun = rig
        .call("auth.two_step_begin", json!({"token": token}))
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

    // No MFA at the provider: the local code is asked.
    rig.idp.set(|b| {
        b.claims.insert("amr".into(), json!(["pwd"]));
    });
    let signed_in_before = rig.audit("sign_in_ok").await.len();
    let (done, page) = rig.sso().await;
    assert_eq!(done["status"], "complete");
    assert!(done.get("token").is_none());
    assert!(page.contains("two-step code"));
    // Not signed in yet: no entry until the code is checked.
    assert_eq!(rig.audit("sign_in_ok").await.len(), signed_in_before);
    let challenge = done["two_step"]["challenge"].as_str().unwrap();
    let now = rig.now.load(Ordering::SeqCst);
    let code = totp(&secret, now);
    let signed_in = rig
        .call(
            "auth.login_code",
            json!({"challenge": challenge, "code": code}),
        )
        .await
        .unwrap();
    assert_eq!(signed_in["user"]["username"], "oidc:ann");
    assert_eq!(signed_in["user"]["two_step"], true);
    // One sign-in, from the code step, with what the provider's step said.
    let ok = rig.audit("sign_in_ok").await;
    assert_eq!(ok.len(), signed_in_before + 1);
    assert_eq!(
        (ok[0].actor.as_str(), ok[0].target.as_str()),
        ("oidc:ann", "oidc:ann")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&ok[0].details).unwrap(),
        json!({"method": "oidc", "provider_mfa": false, "second_step": true})
    );
    assert!(!ok[0].details.contains(challenge) && !ok[0].details.contains(&code));
    rig.now.fetch_add(30, Ordering::SeqCst);

    // MFA at the provider, trusted (the default): no local code.
    rig.idp.set(|b| {
        b.claims.insert("amr".into(), json!(["pwd", "hwk"]));
    });
    let token = rig.sign_in().await;
    assert_eq!(rig.status(&token).await["user"]["username"], "oidc:ann");
    let ok = rig.audit("sign_in_ok").await;
    assert!(
        ok[0].details.contains("\"provider_mfa\":true"),
        "{}",
        ok[0].details
    );

    // Not trusted: the code is asked again.
    rig.call(
        "accounts.oidc.set",
        json!({"oidc": {"trust_provider_mfa": false}}),
    )
    .await
    .unwrap();
    let (done, _) = rig.sso().await;
    assert!(done["two_step"]["challenge"].is_string(), "{done}");
    rig.done();
}

#[tokio::test]
async fn two_step_changes_need_a_recent_single_sign_on() {
    let rig = Rig::new().await;
    let token = rig.sign_in().await;
    rig.state
        .read()
        .await
        .sessions
        .age_sessions_for_test(Duration::from_secs(11 * 60));
    let e = rig
        .call("auth.two_step_begin", json!({"token": token}))
        .await
        .unwrap_err();
    assert_eq!(e.message, SIGN_IN_AGAIN);
    // Their password is the provider's business.
    let e = rig
        .call(
            "auth.change_password",
            json!({"token": token, "current": "x", "new": "another-password-1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.message, CHANGE_WITH_PROVIDER);
    // A local user still needs their password.
    let local = rig
        .call(
            "auth.login",
            json!({"username": "ann", "password": "ann-local-pw"}),
        )
        .await
        .unwrap();
    let e = rig
        .call("auth.two_step_begin", json!({"token": local["token"]}))
        .await
        .unwrap_err();
    assert!(e.message.contains("password"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn the_same_person_keeps_their_name_and_another_cannot_take_it() {
    let rig = Rig::new().await;
    rig.sign_in().await;
    // Another subject at the same provider with the same name.
    rig.idp.set(|b| b.subject = "sub-impostor".into());
    let (done, _) = rig.sso().await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"]
        .as_str()
        .unwrap()
        .contains("already has the name"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(failed[0].details.contains("name_taken"));
    // The same subject under a new name keeps the old record.
    rig.idp.set(|b| {
        b.subject = "sub-ann-0001".into();
        b.claims
            .insert("preferred_username".into(), json!("ann.example"));
    });
    let token = rig.sign_in().await;
    assert_eq!(rig.status(&token).await["user"]["username"], "oidc:ann");
    rig.done();
}

#[tokio::test]
async fn re_checks_keep_update_or_end_sessions_as_the_provider_says() {
    let rig = Rig::new().await;
    rig.idp
        .set(|b| b.userinfo = object(json!({"groups": ["Guards"]})));
    let token = rig.sign_in().await;
    let client = OidcClient::default();
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);

    // Not due yet: the provider is not asked.
    let asked = rig.idp.token_requests().len();
    assert!(rig.recheck(&client, at(5)).await.is_empty());
    assert_eq!(rig.idp.token_requests().len(), asked);

    // Refreshed; UserInfo gives the same groups.
    let outcomes = rig.recheck(&client, at(16)).await;
    assert_eq!(outcomes, vec![("oidc:ann".to_owned(), Outcome::Kept)]);
    let sent = rig.idp.token_requests();
    assert_eq!(sent.last().unwrap()["grant_type"], "refresh_token");

    // Promoted at the provider: the open session follows.
    rig.idp
        .set(|b| b.userinfo = object(json!({"groups": ["Supervisors"]})));
    let outcomes = rig.recheck(&client, at(32)).await;
    assert_eq!(
        outcomes,
        vec![(
            "oidc:ann".to_owned(),
            Outcome::Updated(Grant {
                role: Role::Operator,
                cameras: Vec::new()
            })
        )]
    );
    assert_eq!(rig.status(&token).await["user"]["role"], "operator");
    let changed = rig.audit("user_changed").await;
    assert!(changed
        .iter()
        .any(|c| c.target == "oidc:ann" && c.details.contains("oidc")));

    // Groups from a new ID token, when the refresh gives one.
    rig.idp.set(|b| {
        b.refresh_id_token = true;
        b.claims = ann(&["Admins"]);
    });
    let outcomes = rig.recheck(&client, at(48)).await;
    assert!(matches!(&outcomes[0].1, Outcome::Updated(g) if g.role == Role::Admin));

    // Out of every mapped group: ended, and audited.
    rig.idp.set(|b| b.claims = ann(&["Cleaners"]));
    let outcomes = rig.recheck(&client, at(64)).await;
    assert_eq!(
        outcomes,
        vec![("oidc:ann".to_owned(), Outcome::Revoked("no_mapped_group"))]
    );
    assert!(rig.status(&token).await["user"].is_null());
    let revoked = rig.audit("oidc_session_revoked").await;
    assert_eq!(revoked[0].target, "oidc:ann");
    assert!(revoked[0].details.contains("no_mapped_group"));
    rig.done();
}

#[tokio::test]
async fn a_revoked_refresh_token_ends_the_session_at_once() {
    let rig = Rig::new().await;
    let token = rig.sign_in().await;
    let local = rig
        .call(
            "auth.login",
            json!({"username": "root", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
    let local = local["token"].as_str().unwrap().to_owned();
    rig.idp.revoke_all();
    let client = OidcClient::default();
    let outcomes = rig
        .recheck(&client, Instant::now() + Duration::from_secs(16 * 60))
        .await;
    assert_eq!(
        outcomes,
        vec![("oidc:ann".to_owned(), Outcome::Revoked("token_revoked"))]
    );
    assert!(rig.status(&token).await["user"].is_null());
    assert_eq!(rig.status(&local).await["user"]["username"], "root");
    let revoked = rig.audit("oidc_session_revoked").await;
    assert!(revoked[0].details.contains("token_revoked"));
    rig.done();
}

#[tokio::test]
async fn without_a_refresh_token_userinfo_is_asked() {
    let rig = Rig::new().await;
    rig.idp.set(|b| {
        b.give_refresh_token = false;
        b.userinfo = object(json!({"groups": ["Guards"]}));
    });
    let token = rig.sign_in().await;
    let client = OidcClient::default();
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    let outcomes = rig.recheck(&client, at(16)).await;
    assert_eq!(outcomes, vec![("oidc:ann".to_owned(), Outcome::Kept)]);
    // The access token refused before it expired: revoked there.
    rig.idp.revoke_all();
    let outcomes = rig.recheck(&client, at(32)).await;
    assert_eq!(
        outcomes,
        vec![("oidc:ann".to_owned(), Outcome::Revoked("token_revoked"))]
    );
    assert!(rig.status(&token).await["user"].is_null());
    rig.done();
}

#[tokio::test]
async fn an_unreachable_provider_ends_sessions_only_after_three_intervals() {
    let rig = Rig::new().await;
    rig.idp
        .set(|b| b.userinfo = object(json!({"groups": ["Guards"]})));
    let token = rig.sign_in().await;
    let client = OidcClient::default();
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    rig.idp.set(|b| b.token_status = Some(503));
    for minutes in [16, 31] {
        let outcomes = rig.recheck(&client, at(minutes)).await;
        assert_eq!(
            outcomes,
            vec![("oidc:ann".to_owned(), Outcome::Unreachable)]
        );
        assert_eq!(rig.status(&token).await["user"]["username"], "oidc:ann");
    }
    // Back: confirmed again, and the limit starts over.
    rig.idp.set(|b| b.token_status = None);
    let outcomes = rig.recheck(&client, at(46)).await;
    assert_eq!(outcomes, vec![("oidc:ann".to_owned(), Outcome::Kept)]);
    rig.idp.set(|b| b.token_status = Some(503));
    for minutes in [61, 76] {
        let outcomes = rig.recheck(&client, at(minutes)).await;
        assert_eq!(
            outcomes,
            vec![("oidc:ann".to_owned(), Outcome::Unreachable)]
        );
    }
    let outcomes = rig.recheck(&client, at(91)).await;
    assert_eq!(
        outcomes,
        vec![(
            "oidc:ann".to_owned(),
            Outcome::Revoked("provider_unreachable")
        )]
    );
    assert!(rig.status(&token).await["user"].is_null());
    rig.done();
}

#[tokio::test]
async fn turning_single_sign_on_off_or_removing_the_user_ends_sessions() {
    let rig = Rig::new().await;
    let token = rig.sign_in().await;
    rig.call("accounts.oidc.set", json!({"oidc": {"enabled": false}}))
        .await
        .unwrap();
    assert!(rig.status(&token).await["user"].is_null());
    let e = rig.call("auth.oidc_begin", json!({})).await.unwrap_err();
    assert!(e.message.contains("not turned on"));
    rig.call("accounts.oidc.set", json!({"oidc": {"enabled": true}}))
        .await
        .unwrap();
    assert!(rig.status(&token).await["user"].is_null());

    // Removed by an admin: signed out, and made again at the next sign-in
    // (the audit entry is the settings hook's: audit/diff.rs).
    let token = rig.sign_in().await;
    rig.call("accounts.remove_user", json!({"username": "oidc:ann"}))
        .await
        .unwrap();
    assert!(rig.status(&token).await["user"].is_null());
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["oidc_users"], json!([]));
    rig.sign_in().await;

    // A sign-in under way when it is turned off is cancelled.
    let begun = rig.begin().await;
    rig.call("accounts.oidc.set", json!({"oidc": {"enabled": false}}))
        .await
        .unwrap();
    assert_eq!(
        rig.poll(begun["flow_id"].as_str().unwrap()).await["status"],
        "cancelled"
    );
    rig.done();
}
