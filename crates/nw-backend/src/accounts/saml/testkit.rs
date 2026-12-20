//! Test helpers: IdP keys and certificates, and enveloped XML signatures
//! made the way an IdP makes them. Tests only.
//!
//! The signatures are made with this crate's own canonicalization; the
//! fixture in `testdata/` was signed by libxml2 and OpenSSL instead, so the
//! two implementations are checked against each other too.

use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{self, EcdsaKeyPair, KeyPair as _, RsaKeyPair};

use super::c14n::{self, Options};
use super::dsig;
use super::request::HTTP_REDIRECT;
use super::xml::{self, NS_DSIG, NS_METADATA, NS_PROTOCOL};

const TEST_RSA_PKCS8: &str = include_str!("../oidc/test_rsa_key.b64");

enum Key {
    Rsa(RsaKeyPair),
    Ec(EcdsaKeyPair, &'static rcgen::SignatureAlgorithm),
}

/// An IdP's signing key and its self-signed certificate.
pub struct Signer {
    key: Key,
    /// The certificate (PEM).
    pub pem: String,
}

fn certificate(key_pair: &rcgen::KeyPair) -> String {
    let mut params = rcgen::CertificateParams::new(vec!["idp.example.com".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "idp.example.com");
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::days(1);
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(365);
    params.self_signed(key_pair).unwrap().pem()
}

impl Signer {
    /// RSA 2048 (the OIDC tests' key).
    pub fn rsa() -> Self {
        let der = base64::engine::general_purpose::STANDARD
            .decode(TEST_RSA_PKCS8.split_whitespace().collect::<String>())
            .unwrap();
        let key_pair = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(
            &der.clone().into(),
            &rcgen::PKCS_RSA_SHA256,
        )
        .unwrap();
        Self {
            pem: certificate(&key_pair),
            key: Key::Rsa(RsaKeyPair::from_pkcs8(&der).unwrap()),
        }
    }

    fn ec(algorithm: &'static rcgen::SignatureAlgorithm) -> Self {
        let key_pair = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let fixed = if algorithm == &rcgen::PKCS_ECDSA_P256_SHA256 {
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING
        } else {
            &signature::ECDSA_P384_SHA384_FIXED_SIGNING
        };
        let pair = EcdsaKeyPair::from_pkcs8(fixed, &key_pair.serialize_der(), &SystemRandom::new())
            .unwrap();
        Self {
            pem: certificate(&key_pair),
            key: Key::Ec(pair, algorithm),
        }
    }

    pub fn p256() -> Self {
        Self::ec(&rcgen::PKCS_ECDSA_P256_SHA256)
    }

    pub fn p384() -> Self {
        Self::ec(&rcgen::PKCS_ECDSA_P384_SHA384)
    }

    /// The signature method this key signs with by default.
    pub fn default_method(&self) -> &'static str {
        match &self.key {
            Key::Rsa(_) => dsig::RSA_SHA256,
            Key::Ec(_, alg) if *alg == &rcgen::PKCS_ECDSA_P256_SHA256 => dsig::ECDSA_SHA256,
            Key::Ec(..) => dsig::ECDSA_SHA384,
        }
    }

    /// The public key's bytes (to compare).
    pub fn public(&self) -> Vec<u8> {
        match &self.key {
            Key::Rsa(pair) => pair.public_key().as_ref().to_vec(),
            Key::Ec(pair, _) => pair.public_key().as_ref().to_vec(),
        }
    }

    /// A signature of `message` with `method` (wrong-method signatures are
    /// made with what the key can do, so they fail verification).
    pub fn sign(&self, method: &str, message: &[u8]) -> Vec<u8> {
        let rng = SystemRandom::new();
        match &self.key {
            Key::Rsa(pair) => {
                let padding: &dyn signature::RsaEncoding = match method {
                    dsig::RSA_SHA384 => &signature::RSA_PKCS1_SHA384,
                    dsig::RSA_SHA512 => &signature::RSA_PKCS1_SHA512,
                    _ => &signature::RSA_PKCS1_SHA256,
                };
                let mut out = vec![0u8; pair.public().modulus_len()];
                pair.sign(padding, &rng, message, &mut out).unwrap();
                out
            }
            Key::Ec(pair, _) => pair.sign(&rng, message).unwrap().as_ref().to_vec(),
        }
    }
}

/// How a test signature is made.
pub struct SignOptions {
    /// The signature method; empty: the key's default.
    pub method: &'static str,
    pub digest: &'static str,
    pub canonicalization: &'static str,
    pub transforms: &'static [&'static str],
    /// An `InclusiveNamespaces PrefixList` in the reference's canonicalization.
    pub prefix_list: Option<&'static str>,
}

impl Default for SignOptions {
    fn default() -> Self {
        Self {
            method: "",
            digest: dsig::SHA256,
            canonicalization: dsig::EXC_C14N,
            transforms: &[dsig::ENVELOPED, dsig::EXC_C14N],
            prefix_list: None,
        }
    }
}

/// `xml` with the element named `name` (holding the comment
/// `<!--sig:<name>-->` where its signature goes) signed by `signer`.
pub fn sign(xml: &str, name: &str, id: &str, signer: &Signer, options: &SignOptions) -> String {
    sign_reference(xml, name, id, signer, options)
}

/// [`sign`], the signature going where `<!--sig:<holder>-->` is and naming
/// `#<id>` (which may be another element: wrapping tests).
pub fn sign_reference(
    xml: &str,
    holder: &str,
    id: &str,
    signer: &Signer,
    options: &SignOptions,
) -> String {
    let marker = format!("<!--sig:{holder}-->");
    assert!(xml.contains(&marker), "no {marker}");
    let method = if options.method.is_empty() {
        signer.default_method()
    } else {
        options.method
    };
    // The digest of the referenced element: comments (the markers) and the
    // signature (not there yet) are left out, as the transforms say.
    let digest_uri = options.digest;
    let digest = {
        let doc = xml::parse(xml).unwrap();
        let ids = xml::IdIndex::of(&doc).unwrap();
        let target = doc.get_node(ids.get(id).unwrap()).unwrap();
        let canonical = c14n::canonicalize(
            &doc,
            target,
            &Options {
                with_comments: false,
                inclusive_prefixes: options
                    .prefix_list
                    .map(c14n::prefix_list)
                    .unwrap_or_default(),
                exclude: None,
            },
        )
        .unwrap();
        let algorithm = match digest_uri {
            dsig::SHA384 => &ring::digest::SHA384,
            dsig::SHA512 => &ring::digest::SHA512,
            "http://www.w3.org/2000/09/xmldsig#sha1" => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            _ => &ring::digest::SHA256,
        };
        base64::engine::general_purpose::STANDARD
            .encode(ring::digest::digest(algorithm, canonical.as_bytes()))
    };
    let transforms: String = options
        .transforms
        .iter()
        .map(|t| match (options.prefix_list, *t) {
            (Some(list), dsig::EXC_C14N) => format!(
                "<ds:Transform Algorithm=\"{t}\"><ec:InclusiveNamespaces \
                 xmlns:ec=\"http://www.w3.org/2001/10/xml-exc-c14n#\" PrefixList=\"{list}\"/>\
                 </ds:Transform>"
            ),
            _ => format!("<ds:Transform Algorithm=\"{t}\"/>"),
        })
        .collect();
    let signature = format!(
        "<ds:Signature xmlns:ds=\"http://www.w3.org/2000/09/xmldsig#\"><ds:SignedInfo>\
<ds:CanonicalizationMethod Algorithm=\"{c}\"/><ds:SignatureMethod Algorithm=\"{method}\"/>\
<ds:Reference URI=\"#{id}\"><ds:Transforms>{transforms}</ds:Transforms>\
<ds:DigestMethod Algorithm=\"{digest_uri}\"/><ds:DigestValue>{digest}</ds:DigestValue>\
</ds:Reference></ds:SignedInfo><ds:SignatureValue>@VALUE@</ds:SignatureValue>\
<ds:KeyInfo><ds:X509Data><ds:X509Certificate>ignored</ds:X509Certificate></ds:X509Data>\
</ds:KeyInfo></ds:Signature>",
        c = options.canonicalization,
    );
    let placed = xml.replacen(&marker, &signature, 1);
    // SignedInfo as it stands in the document, canonicalized.
    let value = {
        let doc = xml::parse(&placed).unwrap();
        let info = doc
            .descendants()
            .find(|n| {
                xml::is(*n, xml::NS_DSIG, "SignedInfo")
                    && n.parent_element()
                        .and_then(|s| s.parent_element())
                        .map(|p| p.id())
                        == doc
                            .descendants()
                            .find(|h| {
                                h.is_element() && h.tag_name().name().eq_ignore_ascii_case(holder)
                            })
                            .map(|h| h.id())
            })
            .unwrap();
        let canonical = c14n::canonicalize(
            &doc,
            info,
            &Options {
                with_comments: options.canonicalization == dsig::EXC_C14N_COMMENTS,
                ..Options::default()
            },
        )
        .unwrap();
        base64::engine::general_purpose::STANDARD.encode(signer.sign(method, canonical.as_bytes()))
    };
    placed.replacen("@VALUE@", &value, 1)
}

/// A certificate as metadata carries it (bare base64).
pub fn bare(pem: &str) -> String {
    pem.lines().filter(|l| !l.starts_with("-----")).collect()
}

/// IdP metadata for `entity` signing with `certs` (PEM), with an
/// encryption key and an HTTP-POST service beside what is used.
pub fn idp_metadata(entity: &str, sso: &str, certs: &[&str]) -> String {
    let keys: String = certs
        .iter()
        .map(|c| {
            format!(
                "<md:KeyDescriptor use=\"signing\"><ds:KeyInfo><ds:X509Data>\
<ds:X509Certificate>{}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>",
                bare(c)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?><md:EntityDescriptor xmlns:md=\"{NS_METADATA}\" \
xmlns:ds=\"{NS_DSIG}\" entityID=\"{entity}\"><md:IDPSSODescriptor \
protocolSupportEnumeration=\"{NS_PROTOCOL}\">{keys}\
<md:KeyDescriptor use=\"encryption\"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>bm90LXVzZWQ=\
</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor>\
<md:SingleSignOnService Binding=\"urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST\" \
Location=\"https://idp.example.com/post\"/>\
<md:SingleSignOnService Binding=\"{HTTP_REDIRECT}\" Location=\"{sso}\"/>\
</md:IDPSSODescriptor></md:EntityDescriptor>"
    )
}

pub const IDP: &str = "https://idp.example.com/saml";
pub const SP: &str = "urn:neurowatch:recorder";
pub const ACS: &str = "http://127.0.0.1:8485/saml/acs";
pub const REQUEST_ID: &str = "_request1";
pub const PASSWORD_CONTEXT: &str =
    "urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport";

/// A time as SAML writes it.
pub fn instant(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

/// What goes in a test response. Text fields go in as they are (XML), so
/// tests can put comments or elements in them.
pub struct ResponseParts {
    pub response_id: String,
    pub assertion_id: String,
    pub idp: String,
    pub sp: String,
    pub acs: String,
    pub request_id: String,
    pub name_id: String,
    pub status: String,
    pub issued: time::OffsetDateTime,
    pub not_before: time::OffsetDateTime,
    pub not_on_or_after: time::OffsetDateTime,
    pub confirmation_until: time::OffsetDateTime,
    pub session_not_on_or_after: Option<time::OffsetDateTime>,
    pub authn_context: String,
    /// `(Name, FriendlyName, values)`.
    pub attributes: Vec<(String, String, Vec<String>)>,
    /// Between the response's status and its assertion.
    pub before_assertion: String,
}

impl ResponseParts {
    /// A response to [`REQUEST_ID`] issued at `now`, valid for 5 minutes,
    /// for the user `alice` in the group `nvr-admins`.
    pub fn at(now: time::OffsetDateTime) -> Self {
        Self {
            response_id: "_response1".into(),
            assertion_id: "_assertion1".into(),
            idp: IDP.into(),
            sp: SP.into(),
            acs: ACS.into(),
            request_id: REQUEST_ID.into(),
            name_id: "alice@example.com".into(),
            status: super::response::STATUS_SUCCESS.into(),
            issued: now,
            not_before: now - time::Duration::seconds(30),
            not_on_or_after: now + time::Duration::minutes(5),
            confirmation_until: now + time::Duration::minutes(5),
            session_not_on_or_after: Some(now + time::Duration::hours(8)),
            authn_context: PASSWORD_CONTEXT.into(),
            attributes: vec![
                (
                    "groups".into(),
                    String::new(),
                    vec!["nvr-admins".into(), "staff".into()],
                ),
                (
                    "email".into(),
                    "mail".into(),
                    vec!["alice@example.com".into()],
                ),
                (
                    "displayName".into(),
                    String::new(),
                    vec!["Alice Example".into()],
                ),
            ],
            before_assertion: String::new(),
        }
    }

    /// The response, unsigned: `<!--sig:Response-->` and
    /// `<!--sig:Assertion-->` mark where signatures go.
    pub fn xml(&self) -> String {
        let session = self
            .session_not_on_or_after
            .map(|end| format!(" SessionNotOnOrAfter=\"{}\"", instant(end)))
            .unwrap_or_default();
        let attributes: String = self
            .attributes
            .iter()
            .map(|(name, friendly, values)| {
                let friendly = if friendly.is_empty() {
                    String::new()
                } else {
                    format!(" FriendlyName=\"{friendly}\"")
                };
                let values: String = values
                    .iter()
                    .map(|v| format!("<saml:AttributeValue>{v}</saml:AttributeValue>"))
                    .collect();
                format!("<saml:Attribute Name=\"{name}\"{friendly}>{values}</saml:Attribute>")
            })
            .collect();
        format!(
            "<samlp:Response xmlns:samlp=\"{NS_PROTOCOL}\" \
xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" ID=\"{rid}\" Version=\"2.0\" \
IssueInstant=\"{issued}\" Destination=\"{acs}\" InResponseTo=\"{req}\">\
<saml:Issuer>{idp}</saml:Issuer><!--sig:Response--><samlp:Status>\
<samlp:StatusCode Value=\"{status}\"/></samlp:Status>{before}\
<saml:Assertion ID=\"{aid}\" Version=\"2.0\" IssueInstant=\"{issued}\">\
<saml:Issuer>{idp}</saml:Issuer><!--sig:Assertion--><saml:Subject>\
<saml:NameID Format=\"urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress\">{name_id}</saml:NameID>\
<saml:SubjectConfirmation Method=\"urn:oasis:names:tc:SAML:2.0:cm:bearer\">\
<saml:SubjectConfirmationData InResponseTo=\"{req}\" Recipient=\"{acs}\" \
NotOnOrAfter=\"{confirm}\"/></saml:SubjectConfirmation></saml:Subject>\
<saml:Conditions NotBefore=\"{nbf}\" NotOnOrAfter=\"{exp}\"><saml:AudienceRestriction>\
<saml:Audience>{sp}</saml:Audience></saml:AudienceRestriction></saml:Conditions>\
<saml:AuthnStatement AuthnInstant=\"{issued}\" SessionIndex=\"_session1\"{session}>\
<saml:AuthnContext><saml:AuthnContextClassRef>{context}</saml:AuthnContextClassRef>\
</saml:AuthnContext></saml:AuthnStatement><saml:AttributeStatement>{attributes}\
</saml:AttributeStatement></saml:Assertion></samlp:Response>",
            rid = self.response_id,
            aid = self.assertion_id,
            issued = instant(self.issued),
            acs = self.acs,
            req = self.request_id,
            idp = self.idp,
            status = self.status,
            before = self.before_assertion,
            name_id = self.name_id,
            confirm = instant(self.confirmation_until),
            nbf = instant(self.not_before),
            exp = instant(self.not_on_or_after),
            sp = self.sp,
            context = self.authn_context,
        )
    }
}

/// Which of a response's elements are signed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signed {
    Assertion,
    Response,
    Both,
}

/// `xml` (from [`ResponseParts::xml`], maybe changed) signed by `signer`:
/// the assertion first, so the response's signature covers its signature.
pub fn sign_response(xml: &str, signer: &Signer, signed: Signed) -> String {
    let ids = |xml: &str, name: &str| -> String {
        let doc = xml::parse(xml).unwrap();
        let found = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .unwrap();
        xml::id_of(found).unwrap().to_owned()
    };
    let mut out = xml.to_owned();
    if matches!(signed, Signed::Assertion | Signed::Both) {
        let id = ids(&out, "Assertion");
        out = sign(&out, "Assertion", &id, signer, &SignOptions::default());
    }
    if matches!(signed, Signed::Response | Signed::Both) {
        let id = ids(&out, "Response");
        out = sign(&out, "Response", &id, signer, &SignOptions::default());
    }
    out
}
