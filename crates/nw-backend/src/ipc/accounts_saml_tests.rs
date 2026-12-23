//! SAML sign-in through the accounts handler: the test plays the browser
//! and the IdP, answering each `AuthnRequest` with a response signed the
//! way an IdP signs it, posted to the loopback ACS.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
use time::OffsetDateTime;
use tokio::sync::RwLock;

use super::super::AccountsHandler;
use super::CHANGE_WITH_IDP;
use crate::accounts::saml::testkit::{self, sign_response, ResponseParts, Signed, Signer};
use crate::accounts::saml::{expiry, MFA_CONTEXTS};
use crate::app_state::AppState;
use crate::config::AppConfig;
use crate::pipeline::hwaccel::HwAccelKind;
use nw_core::ipc::RpcError;

const T0: u64 = 1_700_000_000;
const SSO_URL: &str = "https://idp.example.com/sso";

struct Rig {
    h: AccountsHandler,
    state: Arc<RwLock<AppState>>,
    signer: Signer,
    dir: std::path::PathBuf,
    now: Arc<AtomicU64>,
}

/// What the IdP is asked, read back from the address the app opens.
struct Asked {
    flow_id: String,
    request_id: String,
    acs_url: String,
    relay_state: String,
    request: String,
}

fn settings(signer: &Signer) -> Value {
    json!({
        "enabled": true,
        "label": "Example IdP",
        "idp_entity_id": testkit::IDP,
        "sso_url": SSO_URL,
        "idp_certificates": [signer.pem],
        "mappings": [
            {"group": "staff", "role": "viewer", "cameras": ["cam-1"]},
            {"group": "nvr-operators", "role": "operator"},
            {"group": "nvr-admins", "role": "admin"},
        ],
    })
}

impl Rig {
    /// Local admin "root", sign-in on, SAML on with an RSA-signing IdP.
    async fn new() -> Self {
        let rig = Self::without_saml(Signer::rsa()).await;
        rig.call("accounts.saml.set", json!({"saml": settings(&rig.signer)}))
            .await
            .unwrap();
        rig
    }

    async fn without_saml(signer: Signer) -> Self {
        let dir = std::env::temp_dir().join(format!("nw-saml-{}", uuid::Uuid::new_v4()));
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
        let rig = Self {
            h,
            state,
            signer,
            dir,
            now,
        };
        rig.call(
            "accounts.set_user",
            json!({"username": "root", "role": "admin", "password": "root-local-pw"}),
        )
        .await
        .unwrap();
        rig.call("accounts.set_enabled", json!({"enabled": true}))
            .await
            .unwrap();
        rig
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.h.dispatch(method, &params).await
    }

    /// `auth.saml_begin`, and what it asks the IdP.
    async fn begin(&self) -> Asked {
        let begun = self.call("auth.saml_begin", json!({})).await.unwrap();
        let url = url::Url::parse(begun["authorize_url"].as_str().unwrap()).unwrap();
        assert!(url.as_str().starts_with(&format!("{SSO_URL}?")), "{url}");
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let deflated = base64::engine::general_purpose::STANDARD
            .decode(&query["SAMLRequest"])
            .unwrap();
        let mut request = String::new();
        flate2::read::DeflateDecoder::new(deflated.as_slice())
            .read_to_string(&mut request)
            .unwrap();
        let doc = roxmltree::Document::parse(&request).unwrap();
        let root = doc.root_element();
        Asked {
            flow_id: begun["flow_id"].as_str().unwrap().to_owned(),
            request_id: root.attribute("ID").unwrap().to_owned(),
            acs_url: root
                .attribute("AssertionConsumerServiceURL")
                .unwrap()
                .to_owned(),
            relay_state: query["RelayState"].clone(),
            request,
        }
    }

    /// The IdP's answer to `asked`, as `edit` leaves it, signed.
    fn answer(&self, asked: &Asked, edit: impl FnOnce(&mut ResponseParts)) -> String {
        let mut parts = ResponseParts::at(OffsetDateTime::now_utc());
        parts.request_id.clone_from(&asked.request_id);
        parts.acs.clone_from(&asked.acs_url);
        // Each assertion ID is used once (a replay is refused).
        parts.assertion_id = format!("_{}", uuid::Uuid::new_v4().simple());
        edit(&mut parts);
        sign_response(&parts.xml(), &self.signer, Signed::Assertion)
    }

    /// The browser posting `response` to the ACS: its status and page.
    async fn post(acs_url: &str, response: &str, relay_state: &str) -> (u16, String) {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "SAMLResponse",
                &base64::engine::general_purpose::STANDARD.encode(response),
            )
            .append_pair("RelayState", relay_state)
            .finish();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let answer = client
            .post(acs_url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        (status, answer.text().await.unwrap())
    }

    async fn poll(&self, flow_id: &str) -> Value {
        self.call("auth.saml_poll", json!({"flow_id": flow_id}))
            .await
            .unwrap()
    }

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

    /// A whole sign-in with the IdP's answer as `edit` leaves it: the final
    /// poll and the browser's page.
    async fn sso(&self, edit: impl FnOnce(&mut ResponseParts)) -> (Value, String) {
        let asked = self.begin().await;
        let response = self.answer(&asked, edit);
        let (_, page) = Self::post(&asked.acs_url, &response, &asked.relay_state).await;
        (self.outcome(&asked.flow_id).await, page)
    }

    async fn sign_in(&self, edit: impl FnOnce(&mut ResponseParts)) -> String {
        let (done, page) = self.sso(edit).await;
        assert_eq!(done["status"], "complete", "{done} {page}");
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

    fn done(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn groups(names: &[&str]) -> Vec<(String, String, Vec<String>)> {
    vec![
        (
            "groups".into(),
            String::new(),
            names.iter().map(|n| (*n).to_owned()).collect(),
        ),
        (
            "displayName".into(),
            String::new(),
            vec!["Alice Example".into()],
        ),
    ]
}

fn totp(secret: &[u8], at: u64) -> String {
    totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 0, 30, secret.to_vec())
        .unwrap()
        .generate(at)
}

#[tokio::test]
async fn a_saml_user_signs_in_through_the_browser() {
    let rig = Rig::new().await;
    let asked = rig.begin().await;
    // An HTTP-Redirect AuthnRequest naming this sign-in's loopback ACS.
    assert!(asked.request_id.starts_with('_') && asked.request_id.len() > 40);
    assert!(asked.acs_url.starts_with("http://127.0.0.1:"));
    assert!(asked.acs_url.ends_with("/saml/acs"));
    assert!(asked
        .request
        .contains(&format!("Destination=\"{SSO_URL}\"")));
    assert!(asked
        .request
        .contains("<saml:Issuer>urn:neurowatch:recorder</saml:Issuer>"));
    assert!(asked.relay_state.len() >= 43);
    assert_eq!(rig.poll(&asked.flow_id).await["status"], "pending");

    let response = rig.answer(&asked, |_| {});
    let (status, page) = Rig::post(&asked.acs_url, &response, &asked.relay_state).await;
    assert_eq!(status, 200);
    assert!(page.contains("signed in to NeuroWatch"), "{page}");
    assert!(!page.contains("<script"));

    let done = rig.outcome(&asked.flow_id).await;
    assert_eq!(done["status"], "complete", "{done}");
    let user = &done["user"];
    assert_eq!(user["username"], "saml:alice@example.com");
    assert_eq!(user["source"], "saml");
    assert_eq!(user["role"], "admin");
    let token = done["token"].as_str().unwrap();
    assert_eq!(
        rig.status(token).await["user"]["username"],
        "saml:alice@example.com"
    );
    // The IdP's session (8 hours) ends it before the 12-hour maximum.
    let lasts = rig
        .state
        .read()
        .await
        .sessions
        .session_ends_in(token)
        .unwrap();
    assert!(lasts > Duration::from_secs(7 * 3600) && lasts <= Duration::from_secs(8 * 3600));

    let view = rig.call("accounts.get", json!({})).await.unwrap();
    let kept = &view["saml_users"][0];
    assert_eq!(kept["username"], "saml:alice@example.com");
    assert_eq!(kept["display_name"], "Alice Example");
    assert_eq!(kept["source"], "saml");
    assert!(rig.saved().contains("alice@example.com"));
    // No assertion is ever kept.
    assert!(!rig.saved().contains("Assertion"));

    let ok = rig.audit("sign_in_ok").await;
    assert_eq!(ok[0].target, "saml:alice@example.com");
    assert!(
        ok[0].details.contains("\"method\":\"saml\""),
        "{}",
        ok[0].details
    );
    rig.done();
}

#[tokio::test]
async fn groups_give_the_highest_role_and_the_username_attribute_is_used() {
    let rig = Rig::new().await;
    let token = rig.sign_in(|p| p.attributes = groups(&["staff"])).await;
    let user = rig.status(&token).await["user"].clone();
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["cameras"], json!(["cam-1"]));
    let token = rig
        .sign_in(|p| p.attributes = groups(&["staff", "NVR-Operators"]))
        .await;
    assert_eq!(rig.status(&token).await["user"]["role"], "operator");
    // Still one record: the same NameID.
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["saml_users"].as_array().unwrap().len(), 1);

    // A user name from an attribute; the NameID stays who they are.
    rig.call(
        "accounts.saml.set",
        json!({"saml": {"username_attribute": "uid"}}),
    )
    .await
    .unwrap();
    let token = rig
        .sign_in(|p| {
            p.name_id = "00u1a2b3c4".into();
            p.attributes = groups(&["staff"]);
            p.attributes
                .push(("uid".into(), String::new(), vec!["bob".into()]));
        })
        .await;
    assert_eq!(rig.status(&token).await["user"]["username"], "saml:bob");
    rig.done();
}

#[tokio::test]
async fn the_entra_groups_claim_is_found_by_its_uri() {
    let rig = Rig::new().await;
    rig.call(
        "accounts.saml.set",
        json!({"saml": {"groups_attribute": crate::accounts::saml::MICROSOFT_GROUPS_ATTRIBUTE}}),
    )
    .await
    .unwrap();
    let token = rig
        .sign_in(|p| {
            p.attributes = vec![(
                crate::accounts::saml::MICROSOFT_GROUPS_ATTRIBUTE.into(),
                String::new(),
                vec!["nvr-operators".into()],
            )];
        })
        .await;
    assert_eq!(rig.status(&token).await["user"]["role"], "operator");
    rig.done();
}

#[tokio::test]
async fn a_user_in_no_mapped_group_is_refused() {
    let rig = Rig::new().await;
    let (done, page) = rig.sso(|p| p.attributes = groups(&["cleaners"])).await;
    assert_eq!(done["status"], "failed");
    assert!(done.get("token").is_none());
    let error = done["error"].as_str().unwrap();
    assert!(
        error.contains("not allowed to use this recorder"),
        "{error}"
    );
    assert!(page.contains("not allowed to use this recorder"));
    let view = rig.call("accounts.get", json!({})).await.unwrap();
    assert_eq!(view["saml_users"], json!([]));
    let failed = rig.audit("sign_in_failed").await;
    assert_eq!(failed[0].target, "saml:alice@example.com");
    assert!(failed[0].details.contains("no_mapped_group"));
    rig.done();
}

#[tokio::test]
async fn only_the_post_with_the_right_relay_state_goes_on() {
    let rig = Rig::new().await;
    let asked = rig.begin().await;
    let response = rig.answer(&asked, |_| {});
    let (status, page) = Rig::post(&asked.acs_url, &response, "forged-state").await;
    assert_eq!(status, 400);
    assert!(page.contains("out of date"), "{page}");
    assert_eq!(rig.poll(&asked.flow_id).await["status"], "pending");
    // The real one still works, once.
    let (status, _) = Rig::post(&asked.acs_url, &response, &asked.relay_state).await;
    assert_eq!(status, 200);
    assert_eq!(rig.outcome(&asked.flow_id).await["status"], "complete");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let again = client
        .post(&asked.acs_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("SAMLResponse=x")
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    // The listener has stopped (or refuses what it no longer waits for).
    assert!(again.map_or(true, |r| r.status() != 200));
    rig.done();
}

#[tokio::test]
async fn responses_that_fail_their_checks_are_refused_with_the_reason_audited() {
    let rig = Rig::new().await;
    for (edit, reason) in [
        (
            Box::new(|p: &mut ResponseParts| p.sp = "urn:another:app".into())
                as Box<dyn FnOnce(&mut ResponseParts)>,
            "invalid_assertion",
        ),
        (
            Box::new(|p: &mut ResponseParts| p.request_id = "_another".into()),
            "invalid_assertion",
        ),
        (
            Box::new(|p: &mut ResponseParts| {
                p.not_on_or_after = OffsetDateTime::now_utc() - time::Duration::minutes(5);
            }),
            "assertion_time",
        ),
        (
            Box::new(|p: &mut ResponseParts| p.idp = "https://evil.example.com".into()),
            "invalid_assertion",
        ),
    ] {
        let (done, page) = rig.sso(edit).await;
        assert_eq!(done["status"], "failed", "{reason}: {done}");
        assert!(page.contains("Sign-in failed"), "{page}");
        let failed = rig.audit("sign_in_failed").await;
        assert!(
            failed[0].details.contains(reason),
            "{reason}: {}",
            failed[0].details
        );
    }
    // Signed by another key.
    let asked = rig.begin().await;
    let mut parts = ResponseParts::at(OffsetDateTime::now_utc());
    parts.request_id.clone_from(&asked.request_id);
    parts.acs.clone_from(&asked.acs_url);
    let forged = sign_response(&parts.xml(), &Signer::p256(), Signed::Both);
    let (_, page) = Rig::post(&asked.acs_url, &forged, &asked.relay_state).await;
    let done = rig.outcome(&asked.flow_id).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"]
        .as_str()
        .unwrap()
        .contains("could not be verified"));
    assert!(page.contains("could not be verified"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(
        failed[0].details.contains("invalid_signature"),
        "{}",
        failed[0].details
    );
    // Not base64 or not XML.
    let asked = rig.begin().await;
    let body = format!(
        "SAMLResponse=%%%&RelayState={}",
        url::form_urlencoded::byte_serialize(asked.relay_state.as_bytes()).collect::<String>()
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    client
        .post(&asked.acs_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(rig.outcome(&asked.flow_id).await["status"], "failed");
    assert_eq!(
        rig.call("accounts.get", json!({})).await.unwrap()["saml_users"],
        json!([])
    );
    rig.done();
}

#[tokio::test]
async fn an_assertion_is_taken_once() {
    let rig = Rig::new().await;
    rig.sign_in(|p| p.assertion_id = "_once".into()).await;
    // The same assertion again, for another sign-in.
    let (done, page) = rig.sso(|p| p.assertion_id = "_once".into()).await;
    assert_eq!(done["status"], "failed");
    assert!(
        done["error"].as_str().unwrap().contains("already used"),
        "{done}"
    );
    assert!(page.contains("already used"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(
        failed[0].details.contains("assertion_replayed"),
        "{}",
        failed[0].details
    );
    rig.done();
}

#[tokio::test]
async fn a_refusal_at_the_idp_is_shown() {
    let rig = Rig::new().await;
    let asked = rig.begin().await;
    let refusal = format!(
        "<samlp:Response xmlns:samlp=\"urn:oasis:names:tc:SAML:2.0:protocol\" ID=\"_r\" \
         Version=\"2.0\" InResponseTo=\"{}\"><samlp:Status><samlp:StatusCode \
         Value=\"urn:oasis:names:tc:SAML:2.0:status:Responder\"><samlp:StatusCode \
         Value=\"urn:oasis:names:tc:SAML:2.0:status:AuthnFailed\"/></samlp:StatusCode>\
         </samlp:Status></samlp:Response>",
        asked.request_id
    );
    let (_, page) = Rig::post(&asked.acs_url, &refusal, &asked.relay_state).await;
    let done = rig.outcome(&asked.flow_id).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"]
        .as_str()
        .unwrap()
        .contains("cancelled or refused at Example IdP"));
    assert!(page.contains("cancelled or refused"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(
        failed[0].details.contains("idp_refused"),
        "{}",
        failed[0].details
    );
    rig.done();
}

#[tokio::test]
async fn a_cancelled_sign_in_starts_no_session() {
    let rig = Rig::new().await;
    let asked = rig.begin().await;
    let cancelled = rig
        .call("auth.saml_cancel", json!({"flow_id": asked.flow_id}))
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(rig.poll(&asked.flow_id).await["status"], "cancelled");
    rig.done();
}

#[tokio::test]
async fn a_fixed_acs_port_is_used_and_a_new_sign_in_takes_it_over() {
    let rig = Rig::new().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    rig.call("accounts.saml.set", json!({"saml": {"acs_port": port}}))
        .await
        .unwrap();
    let first = rig.begin().await;
    assert_eq!(first.acs_url, format!("http://127.0.0.1:{port}/saml/acs"));
    let second = rig.begin().await;
    assert_eq!(second.acs_url, first.acs_url);
    assert_eq!(rig.poll(&first.flow_id).await["status"], "cancelled");
    let response = rig.answer(&second, |_| {});
    let (status, _) = Rig::post(&second.acs_url, &response, &second.relay_state).await;
    assert_eq!(status, 200);
    assert_eq!(rig.outcome(&second.flow_id).await["status"], "complete");
    // The metadata and the settings name the fixed address.
    let sp = rig
        .call("accounts.saml.sp_metadata", json!({}))
        .await
        .unwrap();
    assert_eq!(sp["acs_url"], first.acs_url.as_str());
    assert!(sp["xml"].as_str().unwrap().contains(&first.acs_url));
    rig.done();
}

#[tokio::test]
async fn the_idp_mfa_stands_for_the_local_code_when_trusted() {
    let rig = Rig::new().await;
    let token = rig.sign_in(|_| {}).await;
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

    // A password at the IdP: the local code is asked.
    let signed_in_before = rig.audit("sign_in_ok").await.len();
    let (done, page) = rig.sso(|_| {}).await;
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
    assert_eq!(signed_in["user"]["username"], "saml:alice@example.com");
    assert_eq!(signed_in["user"]["two_step"], true);
    // One sign-in, from the code step, with what the IdP's step said.
    let ok = rig.audit("sign_in_ok").await;
    assert_eq!(ok.len(), signed_in_before + 1);
    assert_eq!(
        (ok[0].actor.as_str(), ok[0].target.as_str()),
        ("saml:alice@example.com", "saml:alice@example.com")
    );
    let details: Value = serde_json::from_str(&ok[0].details).unwrap();
    assert_eq!(details["method"], "saml");
    assert_eq!(details["second_step"], true);
    assert_eq!(details["provider_mfa"], false);
    assert!(details["authn_context"].is_string(), "{details}");
    assert!(!ok[0].details.contains(challenge) && !ok[0].details.contains(&code));
    rig.now.fetch_add(30, Ordering::SeqCst);

    // Every listed MFA context, trusted (the default): no local code.
    for context in MFA_CONTEXTS {
        let token = rig.sign_in(|p| p.authn_context = (*context).into()).await;
        assert_eq!(
            rig.status(&token).await["user"]["username"],
            "saml:alice@example.com"
        );
    }
    let ok = rig.audit("sign_in_ok").await;
    assert!(
        ok[0].details.contains("\"provider_mfa\":true"),
        "{}",
        ok[0].details
    );
    // Microsoft Entra ID's authentication methods attribute counts too.
    let token = rig
        .sign_in(|p| {
            p.attributes.push((
                crate::accounts::saml::MICROSOFT_AUTHN_METHODS.into(),
                String::new(),
                vec!["http://schemas.microsoft.com/claims/multipleauthn".into()],
            ));
        })
        .await;
    assert!(rig.status(&token).await["user"].is_object());

    // Not trusted: the code is asked again.
    rig.call(
        "accounts.saml.set",
        json!({"saml": {"trust_provider_mfa": false}}),
    )
    .await
    .unwrap();
    let (done, _) = rig
        .sso(|p| p.authn_context = "https://refeds.org/profile/mfa".into())
        .await;
    assert!(done["two_step"]["challenge"].is_string(), "{done}");
    rig.done();
}

#[tokio::test]
async fn a_saml_user_has_no_password_here() {
    let rig = Rig::new().await;
    let token = rig.sign_in(|_| {}).await;
    let e = rig
        .call(
            "auth.change_password",
            json!({"token": token, "current": "x", "new": "another-password-1"}),
        )
        .await
        .unwrap_err();
    assert_eq!(e.message, CHANGE_WITH_IDP);
    rig.state
        .read()
        .await
        .sessions
        .age_sessions_for_test(Duration::from_secs(11 * 60));
    let e = rig
        .call("auth.two_step_begin", json!({"token": token}))
        .await
        .unwrap_err();
    assert!(e.message.contains("sign in again"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn the_session_ends_with_the_idp_session_or_the_maximum() {
    let rig = Rig::new().await;
    rig.call(
        "accounts.saml.set",
        json!({"saml": {"max_session_secs": 3600}}),
    )
    .await
    .unwrap();
    // The IdP says 8 hours; the maximum is 1 hour.
    let token = rig.sign_in(|_| {}).await;
    let sessions = Arc::clone(&rig.state.read().await.sessions);
    let lasts = sessions.session_ends_in(&token).unwrap();
    assert!(lasts > Duration::from_secs(3500) && lasts <= Duration::from_secs(3600));
    // The IdP says 10 minutes.
    let short = rig
        .sign_in(|p| {
            p.session_not_on_or_after =
                Some(OffsetDateTime::now_utc() + time::Duration::minutes(10));
        })
        .await;
    let lasts = sessions.session_ends_in(&short).unwrap();
    assert!(lasts <= Duration::from_secs(600) && lasts > Duration::from_secs(500));

    // Past its end the session is gone and the end is audited once.
    sessions.age_saml_ends_for_test(Duration::from_secs(601));
    assert!(rig.status(&short).await["user"].is_null());
    assert!(rig.status(&token).await["user"].is_object());
    assert_eq!(expiry::sweep(&rig.state).await, 1);
    assert_eq!(expiry::sweep(&rig.state).await, 0);
    let ended = rig.audit("saml_session_ended").await;
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].target, "saml:alice@example.com");
    assert!(
        ended[0].details.contains("session_not_on_or_after"),
        "{}",
        ended[0].details
    );
    rig.done();
}

#[tokio::test]
async fn settings_are_checked_audited_with_a_diff_and_end_sessions_when_off() {
    let rig = Rig::without_saml(Signer::p256()).await;
    // On without what sign-in needs.
    let e = rig
        .call(
            "accounts.saml.set",
            json!({"saml": {"enabled": true, "idp_entity_id": testkit::IDP}}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("sign-in address"), "{}", e.message);
    for bad in [
        json!({"sso_url": "http://idp.example.com/sso"}),
        json!({"idp_certificates": ["-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----"]}),
        json!({"acs_port": 80}),
        json!({"max_session_secs": 60}),
        json!({"groups_attribute": "bad\nname"}),
    ] {
        assert!(
            rig.call("accounts.saml.set", json!({"saml": bad}))
                .await
                .is_err(),
            "{bad}"
        );
    }
    let failed = rig.audit("saml_settings_changed").await;
    assert!(failed.iter().all(|r| r.result == "failed"));

    let saved = rig
        .call("accounts.saml.set", json!({"saml": settings(&rig.signer)}))
        .await
        .unwrap();
    assert_eq!(saved["saml"]["enabled"], true);
    assert_eq!(saved["saml"]["certificates"][0]["key"], "ECDSA P-256");
    let changed = rig.audit("saml_settings_changed").await;
    assert_eq!(changed[0].result, "ok");
    let details = &changed[0].details;
    assert!(details.contains("\"idp_entity_id\""), "{details}");
    assert!(details.contains("\"before\":\"\""), "{details}");
    // Certificates are in the diff by fingerprint, never whole.
    assert!(!details.contains("BEGIN CERTIFICATE"), "{details}");
    let get = rig.call("accounts.saml.get", json!({})).await.unwrap();
    assert_eq!(get["saml"]["idp_entity_id"], testkit::IDP);
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(
        status["saml"],
        json!({"enabled": true, "label": "Example IdP"})
    );

    // A signed-in user is signed out when SAML is turned off.
    let token = rig.sign_in(|_| {}).await;
    rig.call("accounts.saml.set", json!({"saml": {"enabled": false}}))
        .await
        .unwrap();
    assert!(rig.status(&token).await["user"].is_null());
    let ended = rig.audit("saml_session_ended").await;
    assert!(
        ended[0].details.contains("settings_changed"),
        "{}",
        ended[0].details
    );
    let status = rig.call("auth.status", json!({})).await.unwrap();
    assert_eq!(status["saml"], json!({"enabled": false}));
    let e = rig.call("auth.saml_begin", json!({})).await.unwrap_err();
    assert!(e.message.contains("not turned on"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn a_local_admin_is_needed_while_saml_is_on() {
    let rig = Rig::without_saml(Signer::rsa()).await;
    rig.call("accounts.set_enabled", json!({"enabled": false}))
        .await
        .unwrap();
    rig.call("accounts.remove_user", json!({"username": "root"}))
        .await
        .unwrap();
    let e = rig
        .call("accounts.saml.set", json!({"saml": settings(&rig.signer)}))
        .await
        .unwrap_err();
    assert!(e.message.contains("local admin"), "{}", e.message);
    rig.done();

    // On, a SAML admin does not count; the local admin still signs in.
    let rig = Rig::new().await;
    rig.sign_in(|_| {}).await;
    let e = rig
        .call("accounts.remove_user", json!({"username": "root"}))
        .await
        .unwrap_err();
    assert!(e.message.contains("admin"), "{}", e.message);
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
async fn removing_a_saml_user_ends_their_session() {
    let rig = Rig::new().await;
    let token = rig.sign_in(|_| {}).await;
    let view = rig
        .call(
            "accounts.remove_user",
            json!({"username": "saml:alice@example.com"}),
        )
        .await
        .unwrap();
    assert_eq!(view["saml_users"], json!([]));
    assert!(rig.status(&token).await["user"].is_null());
    let e = rig
        .call(
            "accounts.remove_user",
            json!({"username": "saml:alice@example.com"}),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("not found"), "{}", e.message);
    rig.done();
}

#[tokio::test]
async fn another_name_id_cannot_take_a_name() {
    let rig = Rig::new().await;
    rig.call(
        "accounts.saml.set",
        json!({"saml": {"username_attribute": "uid"}}),
    )
    .await
    .unwrap();
    let as_bob = |name_id: &'static str| {
        move |p: &mut ResponseParts| {
            p.name_id = name_id.into();
            p.attributes
                .push(("uid".into(), String::new(), vec!["bob".into()]));
        }
    };
    rig.sign_in(as_bob("bob-0001")).await;
    let (done, _) = rig.sso(as_bob("impostor-0002")).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"]
        .as_str()
        .unwrap()
        .contains("already has the name"));
    let failed = rig.audit("sign_in_failed").await;
    assert!(failed[0].details.contains("name_taken"));
    rig.done();
}

#[tokio::test]
async fn a_test_reports_problems_and_certificates_without_saving() {
    let rig = Rig::without_saml(Signer::rsa()).await;
    let empty = rig.call("accounts.saml.test", json!({})).await.unwrap();
    assert_eq!(empty["ok"], false);
    assert!(empty["errors"].as_array().unwrap().len() >= 3, "{empty}");

    let tested = rig
        .call("accounts.saml.test", json!({"saml": settings(&rig.signer)}))
        .await
        .unwrap();
    assert_eq!(tested["ok"], true, "{tested}");
    assert_eq!(tested["certificates"][0]["key"], "RSA 2048");
    assert_eq!(tested["sp_entity_id"], "urn:neurowatch:recorder");
    // No fixed port: the admin is told why one helps.
    let warnings = tested["warnings"].to_string();
    assert!(
        warnings.contains("fixed ACS port") || warnings.contains("fixed port"),
        "{warnings}"
    );
    // Nothing was saved.
    let get = rig.call("accounts.saml.get", json!({})).await.unwrap();
    assert_eq!(get["saml"]["enabled"], false);
    assert_eq!(get["saml"]["idp_entity_id"], "");

    // A metadata address that cannot be reached is an error, said plainly.
    let unreachable = rig
        .call(
            "accounts.saml.test",
            json!({"saml": {"metadata_url": "https://127.0.0.1:9/metadata"}}),
        )
        .await
        .unwrap();
    assert_eq!(unreachable["ok"], false);
    assert_eq!(unreachable["metadata"]["reachable"], false);
    rig.done();
}

#[tokio::test]
async fn idp_metadata_is_imported_without_saving_and_sp_metadata_exported() {
    let rig = Rig::without_saml(Signer::rsa()).await;
    let other = Signer::p384();
    let xml = testkit::idp_metadata(testkit::IDP, SSO_URL, &[&rig.signer.pem, &other.pem]);
    let found = rig
        .call("accounts.saml.import_metadata", json!({"xml": xml}))
        .await
        .unwrap();
    assert_eq!(found["ok"], true, "{found}");
    assert_eq!(found["entity_id"], testkit::IDP);
    assert_eq!(found["sso_url"], SSO_URL);
    assert_eq!(found["idp_certificates"].as_array().unwrap().len(), 2);
    assert_eq!(found["certificates"][1]["key"], "ECDSA P-384");
    let get = rig.call("accounts.saml.get", json!({})).await.unwrap();
    assert_eq!(get["saml"]["idp_entity_id"], "");

    let bad = rig
        .call("accounts.saml.import_metadata", json!({"xml": "<nope/>"}))
        .await
        .unwrap();
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["reason"], "metadata_error");
    for params in [
        json!({}),
        json!({"xml": "<a/>", "url": "https://idp.example.com/metadata"}),
    ] {
        assert!(rig
            .call("accounts.saml.import_metadata", params)
            .await
            .is_err());
    }
    let unreachable = rig
        .call(
            "accounts.saml.import_metadata",
            json!({"url": "https://127.0.0.1:9/metadata"}),
        )
        .await
        .unwrap();
    assert_eq!(unreachable["ok"], false);
    assert_eq!(unreachable["reason"], "metadata_unreachable");
    let plain = rig
        .call(
            "accounts.saml.import_metadata",
            json!({"url": "http://idp.example.com/metadata"}),
        )
        .await
        .unwrap();
    assert_eq!(plain["ok"], false, "{plain}");

    let sp = rig
        .call(
            "accounts.saml.sp_metadata",
            json!({"saml": {"sp_entity_id": "urn:example:nvr-7"}}),
        )
        .await
        .unwrap();
    let text = sp["xml"].as_str().unwrap();
    assert!(text.contains("entityID=\"urn:example:nvr-7\""), "{text}");
    assert!(text.contains("urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST"));
    assert!(roxmltree::Document::parse(text).is_ok());
    rig.done();
}
