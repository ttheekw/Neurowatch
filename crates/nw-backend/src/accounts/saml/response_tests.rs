use time::{Duration, OffsetDateTime};

use super::*;
use crate::accounts::saml::testkit::{
    self, sign_reference, sign_response, ResponseParts, SignOptions, Signed, Signer, ACS, IDP,
    REQUEST_ID, SP,
};
use crate::accounts::saml::x509;

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
}

fn expect_at(now: OffsetDateTime) -> Expect<'static> {
    Expect {
        idp_entity_id: IDP,
        sp_entity_id: SP,
        acs_url: ACS,
        request_id: REQUEST_ID,
        now,
    }
}

fn keys(signer: &Signer) -> Vec<PublicKey> {
    x509::parse_text(&signer.pem)
        .unwrap()
        .into_iter()
        .map(|c| c.key)
        .collect()
}

fn check(xml: &str, signer: &Signer) -> Result<Assertion, SamlError> {
    validate(xml, &keys(signer), &expect_at(now()))
}

fn signed(parts: &ResponseParts, signer: &Signer) -> String {
    sign_response(&parts.xml(), signer, Signed::Assertion)
}

fn refused_as(result: Result<Assertion, SamlError>) -> &'static str {
    result.unwrap_err().reason()
}

#[test]
fn a_signed_assertion_is_read() {
    let signer = Signer::rsa();
    let assertion = check(&signed(&ResponseParts::at(now()), &signer), &signer).unwrap();
    assert_eq!(assertion.id, "_assertion1");
    assert_eq!(assertion.name_id, "alice@example.com");
    assert_eq!(
        assertion.name_id_format,
        "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress"
    );
    assert_eq!(assertion.authn_context, testkit::PASSWORD_CONTEXT);
    assert_eq!(assertion.values("groups"), vec!["nvr-admins", "staff"]);
    assert_eq!(assertion.values("email"), vec!["alice@example.com"]);
    assert_eq!(assertion.values("displayName"), vec!["Alice Example"]);
    assert_eq!(
        assertion.session_not_on_or_after,
        Some(now() + Duration::hours(8))
    );
    assert_eq!(assertion.valid_until, now() + Duration::minutes(5));
    assert!(assertion.assertion_signed);
}

#[test]
fn every_signing_key_kind_and_place_is_accepted() {
    for signer in [Signer::rsa(), Signer::p256(), Signer::p384()] {
        for which in [Signed::Assertion, Signed::Response, Signed::Both] {
            let xml = sign_response(&ResponseParts::at(now()).xml(), &signer, which);
            let assertion = check(&xml, &signer)
                .unwrap_or_else(|e| panic!("{which:?} with {}: {e}", signer.default_method()));
            assert_eq!(assertion.assertion_signed, which != Signed::Response);
        }
    }
}

#[test]
fn any_of_several_certificates_may_have_signed() {
    let (old, new) = (Signer::p256(), Signer::rsa());
    let xml = signed(&ResponseParts::at(now()), &new);
    let mut both = keys(&old);
    both.extend(keys(&new));
    assert!(validate(&xml, &both, &expect_at(now())).is_ok());
    assert_eq!(refused_as(check(&xml, &old)), "invalid_signature");
}

#[test]
fn attributes_are_found_by_friendly_name_and_any_case() {
    let signer = Signer::p256();
    let assertion = check(&signed(&ResponseParts::at(now()), &signer), &signer).unwrap();
    assert_eq!(assertion.values("mail"), vec!["alice@example.com"]);
    assert_eq!(assertion.values("DISPLAYNAME"), vec!["Alice Example"]);
    assert!(assertion.values("missing").is_empty());
    assert!(assertion.values("").is_empty());
}

#[test]
fn a_changed_assertion_is_refused() {
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer).replace(
        "alice@example.com</saml:NameID>",
        "admin@example.com</saml:NameID>",
    );
    assert_eq!(refused_as(check(&xml, &signer)), "invalid_signature");
    let xml = signed(&ResponseParts::at(now()), &signer).replace("staff", "nvr-admins");
    assert_eq!(refused_as(check(&xml, &signer)), "invalid_signature");
}

#[test]
fn a_changed_response_around_a_signed_one_is_refused() {
    let signer = Signer::rsa();
    let xml = sign_response(&ResponseParts::at(now()).xml(), &signer, Signed::Response)
        .replace("staff", "nvr-admins");
    assert_eq!(refused_as(check(&xml, &signer)), "invalid_signature");
}

#[test]
fn an_unsigned_response_is_refused() {
    let signer = Signer::rsa();
    let error = check(&ResponseParts::at(now()).xml(), &signer).unwrap_err();
    assert!(matches!(error, SamlError::Signature(_)), "{error}");
    assert!(error.to_string().contains("neither"), "{error}");
}

#[test]
fn no_certificate_is_a_settings_problem() {
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer);
    let error = validate(&xml, &[], &expect_at(now())).unwrap_err();
    assert_eq!(error.reason(), "saml_settings");
}

#[test]
fn a_comment_in_the_name_id_does_not_shorten_it() {
    // The IdP signed the attacker's own account; a comment added later is
    // not covered by the signature, and must not cut the name short.
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.name_id = "alice@example.com.evil.test".into();
    let xml = signed(&parts, &signer).replace(
        "alice@example.com.evil.test",
        "alice@example.com<!---->.evil.test",
    );
    let assertion = check(&xml, &signer).unwrap();
    assert_eq!(assertion.name_id, "alice@example.com.evil.test");
}

#[test]
fn an_element_in_the_name_id_is_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.name_id = "alice<b>x</b>".into();
    assert_eq!(
        refused_as(check(&signed(&parts, &signer), &signer)),
        "invalid_response"
    );
}

/// The signed assertion of a genuine response, to wrap in forged ones.
fn genuine_assertion(signer: &Signer) -> String {
    let xml = signed(&ResponseParts::at(now()), signer);
    let start = xml.find("<saml:Assertion").unwrap();
    let end = xml.find("</saml:Assertion>").unwrap() + "</saml:Assertion>".len();
    xml[start..end].to_owned()
}

fn forged_assertion() -> String {
    let mut parts = ResponseParts::at(now());
    parts.assertion_id = "_evil".into();
    parts.name_id = "mallory@example.com".into();
    let xml = parts.xml();
    let start = xml.find("<saml:Assertion").unwrap();
    let end = xml.find("</saml:Assertion>").unwrap() + "</saml:Assertion>".len();
    xml[start..end].to_owned()
}

fn response_around(inner: &str) -> String {
    let xml = ResponseParts::at(now()).xml();
    let start = xml.find("<saml:Assertion").unwrap();
    let end = xml.find("</saml:Assertion>").unwrap() + "</saml:Assertion>".len();
    format!("{}{inner}{}", &xml[..start], &xml[end..])
}

#[test]
fn a_forged_assertion_beside_a_signed_one_is_refused() {
    let signer = Signer::rsa();
    for inner in [
        format!("{}{}", forged_assertion(), genuine_assertion(&signer)),
        format!("{}{}", genuine_assertion(&signer), forged_assertion()),
    ] {
        let error = check(&response_around(&inner), &signer).unwrap_err();
        assert!(
            error.to_string().contains("exactly one assertion"),
            "{error}"
        );
    }
}

#[test]
fn a_signed_assertion_hidden_in_extensions_is_refused() {
    let signer = Signer::rsa();
    let inner = format!(
        "<samlp:Extensions>{}</samlp:Extensions>{}",
        genuine_assertion(&signer),
        forged_assertion()
    );
    let error = check(&response_around(&inner), &signer).unwrap_err();
    assert!(
        error.to_string().contains("exactly one assertion"),
        "{error}"
    );
}

#[test]
fn a_signed_assertion_inside_the_forged_one_is_refused() {
    let signer = Signer::rsa();
    let forged = forged_assertion().replace(
        "<!--sig:Assertion-->",
        &format!("<!--sig:Assertion-->{}", genuine_assertion(&signer)),
    );
    let error = check(&response_around(&forged), &signer).unwrap_err();
    assert_eq!(error.reason(), "invalid_response");
}

#[test]
fn a_duplicate_id_is_refused() {
    // Another element takes the signed assertion's ID: a lookup by ID could
    // otherwise find either.
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer).replacen(
        "<saml:Assertion",
        "<samlp:Extensions><x ID=\"_assertion1\"/></samlp:Extensions><saml:Assertion",
        1,
    );
    let error = check(&xml, &signer).unwrap_err();
    assert_eq!(error.reason(), "invalid_response", "{error}");
}

#[test]
fn a_signature_of_another_element_is_refused() {
    // On the response, but naming the (unsigned, changeable) assertion.
    let signer = Signer::rsa();
    let xml = ResponseParts::at(now()).xml();
    let xml = sign_reference(
        &xml,
        "Response",
        "_assertion1",
        &signer,
        &SignOptions::default(),
    );
    assert_eq!(refused_as(check(&xml, &signer)), "invalid_signature");
}

#[test]
fn a_signature_somewhere_else_is_refused() {
    let signer = Signer::rsa();
    let xml = ResponseParts::at(now())
        .xml()
        .replace("<saml:Subject>", "<saml:Subject><!--sig:Subject-->");
    let xml = sign_reference(
        &xml,
        "Subject",
        "_assertion1",
        &signer,
        &SignOptions::default(),
    );
    let error = check(&xml, &signer).unwrap_err();
    assert!(error.to_string().contains("somewhere other"), "{error}");
}

#[test]
fn sha1_is_refused() {
    let signer = Signer::rsa();
    let options = SignOptions {
        digest: "http://www.w3.org/2000/09/xmldsig#sha1",
        ..SignOptions::default()
    };
    let xml = testkit::sign(
        &ResponseParts::at(now()).xml(),
        "Assertion",
        "_assertion1",
        &signer,
        &options,
    );
    let error = check(&xml, &signer).unwrap_err();
    assert!(error.to_string().contains("SHA-1"), "{error}");
}

#[test]
fn a_refusal_from_the_idp_is_reported() {
    let signer = Signer::rsa();
    let success =
        format!("<samlp:Status><samlp:StatusCode Value=\"{STATUS_SUCCESS}\"/></samlp:Status>");
    let refusal = "<samlp:Status><samlp:StatusCode \
                   Value=\"urn:oasis:names:tc:SAML:2.0:status:Responder\"><samlp:StatusCode \
                   Value=\"urn:oasis:names:tc:SAML:2.0:status:AuthnFailed\"/></samlp:StatusCode>\
                   <samlp:StatusMessage>User cancelled</samlp:StatusMessage></samlp:Status>";
    // A refusal holds no assertion, and is reported before anything else.
    let xml = response_around("").replace(&success, refusal);
    match check(&xml, &signer).unwrap_err() {
        SamlError::Status {
            code,
            detail,
            message,
        } => {
            assert_eq!(code, "Responder");
            assert_eq!(detail.as_deref(), Some("AuthnFailed"));
            assert_eq!(message.as_deref(), Some("User cancelled"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn another_issuer_is_refused() {
    let signer = Signer::rsa();
    // The response's issuer.
    let xml = ResponseParts::at(now()).xml().replacen(
        &format!("<saml:Issuer>{IDP}</saml:Issuer>"),
        "<saml:Issuer>https://evil.example.com</saml:Issuer>",
        1,
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(matches!(error, SamlError::Invalid(_)), "{error}");
    // The assertion's.
    let mut parts = ResponseParts::at(now());
    parts.idp = "https://evil.example.com".into();
    let xml = parts.xml().replacen(
        "<saml:Issuer>https://evil.example.com</saml:Issuer>",
        &format!("<saml:Issuer>{IDP}</saml:Issuer>"),
        1,
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(matches!(error, SamlError::Invalid(_)), "{error}");
    assert!(error.to_string().contains("evil.example.com"), "{error}");
}

#[test]
fn an_assertion_without_issuer_is_refused_but_the_response_may_omit_it() {
    let signer = Signer::rsa();
    let issuer = format!("<saml:Issuer>{IDP}</saml:Issuer>");
    let xml = ResponseParts::at(now()).xml().replacen(&issuer, "", 1);
    assert!(check(&sign_response(&xml, &signer, Signed::Assertion), &signer).is_ok());
    let xml = ResponseParts::at(now()).xml().replace(
        &format!("{issuer}<!--sig:Assertion-->"),
        "<!--sig:Assertion-->",
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("no issuer"), "{error}");
}

#[test]
fn an_answer_to_another_request_is_refused() {
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer);
    let expect = Expect {
        request_id: "_another",
        ..expect_at(now())
    };
    let error = validate(&xml, &keys(&signer), &expect).unwrap_err();
    assert!(error.to_string().contains("InResponseTo"), "{error}");
    // Unsolicited (IdP-initiated): no InResponseTo at all.
    let xml =
        ResponseParts::at(now())
            .xml()
            .replacen(&format!(" InResponseTo=\"{REQUEST_ID}\""), "", 1);
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("IdP-initiated"), "{error}");
}

#[test]
fn the_confirmation_must_answer_this_request() {
    let signer = Signer::rsa();
    // The response answers it, the assertion's confirmation another one.
    let xml = ResponseParts::at(now()).xml().replace(
        &format!("<saml:SubjectConfirmationData InResponseTo=\"{REQUEST_ID}\""),
        "<saml:SubjectConfirmationData InResponseTo=\"_another\"",
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("bearer confirmation"), "{error}");
}

#[test]
fn another_destination_or_recipient_is_refused() {
    let signer = Signer::rsa();
    let xml = ResponseParts::at(now()).xml().replacen(
        &format!("Destination=\"{ACS}\""),
        "Destination=\"https://evil.example.com/acs\"",
        1,
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("Destination"), "{error}");
    // No Destination is allowed (it is optional when signed per assertion).
    let xml = ResponseParts::at(now())
        .xml()
        .replacen(&format!(" Destination=\"{ACS}\""), "", 1);
    assert!(check(&sign_response(&xml, &signer, Signed::Assertion), &signer).is_ok());
    let xml = ResponseParts::at(now()).xml().replacen(
        &format!("Recipient=\"{ACS}\""),
        "Recipient=\"http://127.0.0.1:9999/saml/acs\"",
        1,
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("Recipient"), "{error}");
}

#[test]
fn another_audience_is_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.sp = "urn:another:app".into();
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert!(error.to_string().contains("audience"), "{error}");
    // Every restriction must name this recorder.
    let xml = ResponseParts::at(now()).xml().replace(
        "</saml:AudienceRestriction>",
        "</saml:AudienceRestriction><saml:AudienceRestriction><saml:Audience>urn:another:app\
         </saml:Audience></saml:AudienceRestriction>",
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("audience"), "{error}");
    // None at all.
    let xml = ResponseParts::at(now()).xml().replace(
        &format!("<saml:AudienceRestriction><saml:Audience>{SP}</saml:Audience></saml:AudienceRestriction>"),
        "",
    );
    let error = check(&sign_response(&xml, &signer, Signed::Assertion), &signer).unwrap_err();
    assert!(error.to_string().contains("no audience"), "{error}");
    // One of several audiences in one restriction is enough.
    let xml = ResponseParts::at(now()).xml().replace(
        &format!("<saml:Audience>{SP}</saml:Audience>"),
        &format!(
            "<saml:Audience>urn:another:app</saml:Audience><saml:Audience>{SP}</saml:Audience>"
        ),
    );
    assert!(check(&sign_response(&xml, &signer, Signed::Assertion), &signer).is_ok());
}

#[test]
fn times_allow_a_minute_of_clock_skew() {
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer);
    let at = |when: OffsetDateTime| validate(&xml, &keys(&signer), &expect_at(when));
    // This computer's clock 55 s behind the IdP's, or 59 s past the end.
    assert!(at(now() - Duration::seconds(55)).is_ok());
    assert!(at(now() + Duration::minutes(5) + Duration::seconds(59)).is_ok());
    // Beyond the skew either way.
    assert_eq!(
        at(now() - Duration::seconds(65)).unwrap_err().reason(),
        "assertion_time"
    );
    let late = at(now() + Duration::minutes(6)).unwrap_err();
    // The confirmation and the conditions end together; the confirmation
    // is checked first.
    assert_eq!(late.reason(), "invalid_assertion", "{late}");
}

#[test]
fn an_assertion_not_valid_yet_is_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.not_before = now() + Duration::seconds(50);
    assert!(check(&signed(&parts, &signer), &signer).is_ok());
    parts.not_before = now() + Duration::seconds(90);
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert_eq!(error.reason(), "assertion_time", "{error}");
    assert!(error.to_string().contains("not valid yet"), "{error}");
}

#[test]
fn expired_conditions_are_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.not_on_or_after = now() - Duration::minutes(2);
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert_eq!(error.reason(), "assertion_time", "{error}");
    assert!(error.to_string().contains("expired"), "{error}");
}

#[test]
fn an_expired_confirmation_is_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.confirmation_until = now() - Duration::minutes(2);
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert!(error.to_string().contains("bearer confirmation"), "{error}");
}

#[test]
fn the_shorter_end_is_how_long_the_id_is_kept() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.confirmation_until = now() + Duration::minutes(2);
    let assertion = check(&signed(&parts, &signer), &signer).unwrap();
    assert_eq!(assertion.valid_until, now() + Duration::minutes(2));
}

#[test]
fn a_response_from_the_future_is_refused() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.issued = now() + Duration::minutes(3);
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert_eq!(error.reason(), "assertion_time", "{error}");
}

#[test]
fn an_ended_idp_session_is_refused_and_none_is_fine() {
    let signer = Signer::rsa();
    let mut parts = ResponseParts::at(now());
    parts.session_not_on_or_after = Some(now() - Duration::seconds(1));
    let error = check(&signed(&parts, &signer), &signer).unwrap_err();
    assert_eq!(error.reason(), "assertion_time", "{error}");
    parts.session_not_on_or_after = None;
    let assertion = check(&signed(&parts, &signer), &signer).unwrap();
    assert_eq!(assertion.session_not_on_or_after, None);
}

#[test]
fn an_encrypted_assertion_is_refused() {
    let signer = Signer::rsa();
    let inner = "<saml:EncryptedAssertion><xenc:EncryptedData \
                 xmlns:xenc=\"http://www.w3.org/2001/04/xmlenc#\"/></saml:EncryptedAssertion>";
    let error = check(&response_around(inner), &signer).unwrap_err();
    assert!(error.to_string().contains("encrypted"), "{error}");
}

#[test]
fn a_document_type_or_entity_is_refused() {
    let signer = Signer::rsa();
    let xml = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE r [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>{}",
        signed(&ResponseParts::at(now()), &signer)
    );
    assert_eq!(refused_as(check(&xml, &signer)), "invalid_response");
}

#[test]
fn something_else_than_a_saml_2_response_is_refused() {
    let signer = Signer::rsa();
    for xml in [
        "<a/>".to_owned(),
        "not xml".to_owned(),
        signed(&ResponseParts::at(now()), &signer).replacen(
            "Version=\"2.0\"",
            "Version=\"1.1\"",
            1,
        ),
    ] {
        assert_eq!(
            refused_as(check(&xml, &signer)),
            "invalid_response",
            "{xml}"
        );
    }
}

#[test]
fn a_response_without_assertion_is_refused() {
    let signer = Signer::rsa();
    let error = check(&response_around(""), &signer).unwrap_err();
    assert!(error.to_string().contains("no assertion"), "{error}");
}

#[test]
fn whitespace_and_line_breaks_in_the_signature_value_are_fine() {
    // IdPs wrap base64 at 64 or 76 characters.
    let signer = Signer::rsa();
    let xml = signed(&ResponseParts::at(now()), &signer);
    let start = xml.find("<ds:SignatureValue>").unwrap() + "<ds:SignatureValue>".len();
    let end = xml.find("</ds:SignatureValue>").unwrap();
    let value = &xml[start..end];
    let wrapped: String = value
        .as_bytes()
        .chunks(64)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let xml = format!("{}{wrapped}{}", &xml[..start], &xml[end..]);
    assert!(check(&xml, &signer).is_ok());
}

/// Responses signed by libxml2's exclusive canonicalization and OpenSSL
/// (not by this crate), pretty-printed as IdPs send them, with a comment
/// and an `InclusiveNamespaces` list in the assertion's signature.
mod interop {
    use super::*;

    const RSA_ASSERTION: &str = include_str!("testdata/rsa_signed_assertion.xml");
    const P256_RESPONSE: &str = include_str!("testdata/p256_signed_response.xml");
    const BOTH: &str = include_str!("testdata/both_signed.xml");
    const RSA_PEM: &str = include_str!("testdata/rsa_idp.crt");
    const P256_PEM: &str = include_str!("testdata/p256_idp.crt");
    const P384_PEM: &str = include_str!("testdata/p384_idp.crt");

    fn keys_of(pems: &[&str]) -> Vec<PublicKey> {
        pems.iter()
            .flat_map(|pem| x509::parse_text(pem).unwrap())
            .map(|c| c.key)
            .collect()
    }

    fn read(xml: &str, pems: &[&str]) -> Result<Assertion, SamlError> {
        validate(xml, &keys_of(pems), &expect_at(now()))
    }

    fn assert_fixture_user(assertion: &Assertion) {
        assert_eq!(assertion.id, "_fx-assertion");
        assert_eq!(assertion.name_id, "fx-user-0001");
        assert_eq!(
            assertion.values("groups"),
            vec!["nvr-admins", "Café & staff"]
        );
        assert_eq!(assertion.values("email"), vec!["fx@example.com"]);
        assert_eq!(
            assertion.session_not_on_or_after,
            Some(now() + Duration::hours(8))
        );
    }

    #[test]
    fn an_rsa_signed_assertion_verifies() {
        let assertion = read(RSA_ASSERTION, &[RSA_PEM]).unwrap();
        assert_fixture_user(&assertion);
        assert!(assertion.assertion_signed);
    }

    #[test]
    fn an_ecdsa_signed_response_verifies() {
        let assertion = read(P256_RESPONSE, &[P256_PEM]).unwrap();
        assert_fixture_user(&assertion);
        assert!(!assertion.assertion_signed);
    }

    #[test]
    fn both_signatures_verify_and_each_key_is_needed() {
        let assertion = read(BOTH, &[RSA_PEM, P384_PEM]).unwrap();
        assert!(assertion.assertion_signed);
        assert_eq!(refused_as(read(BOTH, &[RSA_PEM])), "invalid_signature");
        assert_eq!(refused_as(read(BOTH, &[P384_PEM])), "invalid_signature");
    }

    #[test]
    fn another_key_or_a_changed_byte_is_refused() {
        assert_eq!(
            refused_as(read(RSA_ASSERTION, &[P256_PEM])),
            "invalid_signature"
        );
        for (xml, pem) in [(RSA_ASSERTION, RSA_PEM), (P256_RESPONSE, P256_PEM)] {
            let changed = xml.replace("nvr-admins", "nvr-admin5");
            assert_eq!(refused_as(read(&changed, &[pem])), "invalid_signature");
        }
    }

    #[test]
    fn a_comment_or_whitespace_outside_the_signed_element_does_not_matter() {
        // Before the assertion, in the unsigned response.
        let changed = RSA_ASSERTION.replacen("<samlp:Status>", "<!-- added --><samlp:Status>", 1);
        assert!(read(&changed, &[RSA_PEM]).is_ok());
        // A comment inside the signed assertion: left out of its digest.
        let changed =
            RSA_ASSERTION.replacen("<saml:Conditions", "<!-- added --><saml:Conditions", 1);
        assert!(read(&changed, &[RSA_PEM]).is_ok());
    }

    #[test]
    fn the_fixture_is_valid_only_in_its_time() {
        let late = Expect {
            now: now() + Duration::minutes(7),
            ..expect_at(now())
        };
        assert!(validate(RSA_ASSERTION, &keys_of(&[RSA_PEM]), &late).is_err());
    }
}
