//! Checking a SAML `Response` the IdP sent back (HTTP-POST binding), and
//! reading the one assertion in it.
//!
//! In this order, each step refusing the response when it fails:
//!
//! 1. **Read safely** ([`super::xml`]): no DTD or entities, bounded, every
//!    ID unique in the whole document.
//! 2. **Shape.** The root is a SAML 2.0 `samlp:Response`. It holds exactly
//!    one `saml:Assertion` in the whole document, as its direct child; an
//!    encrypted assertion is refused (not supported). Every `ds:Signature`
//!    is a direct child of the response or of that assertion, nowhere else.
//! 3. **Status** `urn:oasis:names:tc:SAML:2.0:status:Success`; otherwise the
//!    IdP's refusal is reported (its codes and message, cleaned).
//! 4. **Signatures** ([`super::dsig`]) with the configured certificates
//!    only: the assertion's, the response's, or both; every signature
//!    present must verify, and at least one must cover the assertion.
//! 5. **The response:** `InResponseTo` is the pending `AuthnRequest`'s ID,
//!    `Destination` (when given) is this sign-in's ACS address, `Issuer`
//!    (when given) is the IdP's entity ID.
//! 6. **The verified assertion** (and only it): `Issuer` is the IdP;
//!    `Subject/NameID`; a bearer `SubjectConfirmation` whose data has this
//!    ACS address as `Recipient`, the request's ID as `InResponseTo` and a
//!    `NotOnOrAfter` still ahead; `Conditions` with times that hold now and
//!    an `AudienceRestriction` naming this recorder's SP entity ID; an
//!    `AuthnStatement` (its `AuthnContextClassRef` and
//!    `SessionNotOnOrAfter`); and the attributes.
//!
//! Times allow [`CLOCK_SKEW`] either way.

use roxmltree::{Document, Node};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::dsig;
use super::x509::PublicKey;
use super::xml::{self, IdIndex, NS_ASSERTION, NS_DSIG, NS_PROTOCOL};
use super::SamlError;

/// How far apart this recorder's and the IdP's clocks may be.
pub const CLOCK_SKEW: time::Duration = time::Duration::seconds(60);
pub const STATUS_SUCCESS: &str = "urn:oasis:names:tc:SAML:2.0:status:Success";
pub const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const ENTITY_FORMAT: &str = "urn:oasis:names:tc:SAML:2.0:nameid-format:entity";
/// Most attributes and values read from one assertion.
const MAX_ATTRIBUTES: usize = 200;
const MAX_VALUES: usize = 1000;
/// Longest attribute value kept, in characters.
const MAX_VALUE: usize = 1024;

/// What this sign-in expects of the response.
#[derive(Debug, Clone)]
pub struct Expect<'a> {
    pub idp_entity_id: &'a str,
    pub sp_entity_id: &'a str,
    pub acs_url: &'a str,
    pub request_id: &'a str,
    pub now: OffsetDateTime,
}

/// An attribute of the assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub name: String,
    pub friendly_name: String,
    pub values: Vec<String>,
}

/// What a verified assertion says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    /// Its `ID` (single use: [`super::replay`]).
    pub id: String,
    pub name_id: String,
    pub name_id_format: String,
    pub attributes: Vec<Attribute>,
    /// `AuthnContextClassRef`, if given.
    pub authn_context: String,
    /// `SessionNotOnOrAfter`, if given.
    pub session_not_on_or_after: Option<OffsetDateTime>,
    /// The earliest `NotOnOrAfter` of its conditions and confirmation: how
    /// long its ID must be remembered.
    pub valid_until: OffsetDateTime,
    /// Whether the assertion's own signature was checked (else the
    /// response's covered it).
    pub assertion_signed: bool,
}

impl Assertion {
    /// The values of the attribute `name` (by name, then friendly name;
    /// case does not matter).
    pub fn values(&self, name: &str) -> Vec<String> {
        let name = name.trim();
        if name.is_empty() {
            return Vec::new();
        }
        let found = self
            .attributes
            .iter()
            .filter(|a| a.name == name)
            .chain(self.attributes.iter().filter(|a| {
                a.name != name
                    && (a.name.eq_ignore_ascii_case(name)
                        || a.friendly_name.eq_ignore_ascii_case(name))
            }))
            .next();
        found.map(|a| a.values.clone()).unwrap_or_default()
    }
}

fn malformed(text: impl Into<String>) -> SamlError {
    SamlError::Malformed(text.into())
}

fn invalid(text: impl Into<String>) -> SamlError {
    SamlError::Invalid(text.into())
}

/// A short piece of text from the response, safe to log and show.
pub fn clean(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// An `xs:dateTime` (with a zone, as SAML requires).
pub fn parse_time(text: &str, what: &str) -> Result<OffsetDateTime, SamlError> {
    OffsetDateTime::parse(text.trim(), &Rfc3339)
        .map_err(|_| malformed(format!("its {what} is not a valid time")))
}

fn time_attribute(node: Node, name: &str) -> Result<Option<OffsetDateTime>, SamlError> {
    node.attribute(name)
        .map(|value| parse_time(value, name))
        .transpose()
}

/// Same text, compared whole.
fn same(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

fn check_issuer(node: Node, expect: &Expect, required: bool) -> Result<(), SamlError> {
    let issuer = xml::only_child(node, NS_ASSERTION, "Issuer").map_err(malformed)?;
    let Some(issuer) = issuer else {
        if required {
            return Err(invalid("the assertion names no issuer"));
        }
        return Ok(());
    };
    if let Some(format) = issuer.attribute("Format") {
        if !same(format, ENTITY_FORMAT) {
            return Err(invalid("the issuer is not an entity ID"));
        }
    }
    let value = xml::text_of(issuer).map_err(malformed)?;
    if !same(&value, expect.idp_entity_id) {
        return Err(invalid(format!(
            "it was issued by '{}', not the IdP entity ID configured",
            clean(&value, 200)
        )));
    }
    Ok(())
}

/// The status, or the IdP's refusal.
fn check_status(response: Node) -> Result<(), SamlError> {
    let status = xml::only_child(response, NS_PROTOCOL, "Status")
        .map_err(malformed)?
        .ok_or_else(|| malformed("it has no status"))?;
    let code = xml::only_child(status, NS_PROTOCOL, "StatusCode")
        .map_err(malformed)?
        .ok_or_else(|| malformed("it has no status code"))?;
    let value = code.attribute("Value").unwrap_or_default();
    if same(value, STATUS_SUCCESS) {
        return Ok(());
    }
    let short = |uri: &str| clean(uri.rsplit(':').next().unwrap_or(uri), 64);
    let nested = xml::only_child(code, NS_PROTOCOL, "StatusCode")
        .ok()
        .flatten()
        .and_then(|n| n.attribute("Value"))
        .map(short);
    let message = xml::only_child(status, NS_PROTOCOL, "StatusMessage")
        .ok()
        .flatten()
        .and_then(|n| xml::text_of(n).ok())
        .map(|m| clean(&m, 200))
        .filter(|m| !m.is_empty());
    Err(SamlError::Status {
        code: short(value),
        detail: nested,
        message,
    })
}

/// Whether `node` is a bearer confirmation this sign-in accepts.
fn confirmation_holds(node: Node, expect: &Expect) -> Result<Option<OffsetDateTime>, SamlError> {
    if !same(node.attribute("Method").unwrap_or_default(), BEARER) {
        return Ok(None);
    }
    let Some(data) =
        xml::only_child(node, NS_ASSERTION, "SubjectConfirmationData").map_err(malformed)?
    else {
        return Ok(None);
    };
    if !same(
        data.attribute("Recipient").unwrap_or_default(),
        expect.acs_url,
    ) {
        return Ok(None);
    }
    if !same(
        data.attribute("InResponseTo").unwrap_or_default(),
        expect.request_id,
    ) {
        return Ok(None);
    }
    let Some(until) = time_attribute(data, "NotOnOrAfter")? else {
        return Ok(None);
    };
    if expect.now >= until + CLOCK_SKEW {
        return Ok(None);
    }
    if let Some(from) = time_attribute(data, "NotBefore")? {
        if expect.now + CLOCK_SKEW < from {
            return Ok(None);
        }
    }
    Ok(Some(until))
}

/// The attributes of the assertion's attribute statements.
fn attributes_of(assertion: Node) -> Result<Vec<Attribute>, SamlError> {
    let mut attributes = Vec::new();
    let mut values_read = 0usize;
    for statement in xml::children(assertion, NS_ASSERTION, "AttributeStatement") {
        for node in xml::children(statement, NS_ASSERTION, "Attribute") {
            if attributes.len() >= MAX_ATTRIBUTES {
                return Ok(attributes);
            }
            let mut values = Vec::new();
            for value in xml::children(node, NS_ASSERTION, "AttributeValue") {
                values_read += 1;
                if values_read > MAX_VALUES {
                    break;
                }
                // Values holding elements (structured values) are skipped.
                if let Ok(text) = xml::text_of(value) {
                    let text = text.trim();
                    if !text.is_empty()
                        && text.chars().count() <= MAX_VALUE
                        && !text.chars().any(char::is_control)
                    {
                        values.push(text.to_owned());
                    }
                }
            }
            attributes.push(Attribute {
                name: clean(node.attribute("Name").unwrap_or_default(), 512),
                friendly_name: clean(node.attribute("FriendlyName").unwrap_or_default(), 256),
                values,
            });
        }
    }
    Ok(attributes)
}

/// Check `xml` (a decoded `SAMLResponse`) against `keys` and `expect`; the
/// verified assertion's contents, or why it is refused.
pub fn validate(
    xml_text: &str,
    keys: &[PublicKey],
    expect: &Expect,
) -> Result<Assertion, SamlError> {
    let doc = xml::parse(xml_text).map_err(malformed)?;
    let ids = IdIndex::of(&doc).map_err(malformed)?;
    let response = doc.root_element();
    if !xml::is(response, NS_PROTOCOL, "Response") {
        return Err(malformed("it is not a SAML response"));
    }
    if response.attribute("Version") != Some("2.0") {
        return Err(malformed("it is not SAML 2.0"));
    }
    if xml::id_of(response).is_none_or(str::is_empty) {
        return Err(malformed("the response has no ID"));
    }
    // Exactly one assertion in the whole document, the response's child.
    if doc
        .descendants()
        .any(|n| xml::is(n, NS_ASSERTION, "EncryptedAssertion"))
    {
        return Err(malformed(
            "the assertion is encrypted, which is not supported; turn off assertion \
             encryption for this application at the IdP",
        ));
    }
    let assertions: Vec<Node> = doc
        .descendants()
        .filter(|n| xml::is(*n, NS_ASSERTION, "Assertion"))
        .collect();
    // The status first: a refusal holds no assertion.
    check_status(response)?;
    let assertion = match assertions.as_slice() {
        [one] if one.parent_element().map(|p| p.id()) == Some(response.id()) => *one,
        [] => return Err(malformed("it holds no assertion")),
        _ => {
            return Err(malformed(
                "it must hold exactly one assertion, directly in the response",
            ))
        }
    };
    verify_signatures(&doc, &ids, response, assertion, keys)
        .and_then(|assertion_signed| read(response, assertion, expect, assertion_signed))
}

/// Check every signature; `Ok(true)` when the assertion's own was among
/// them.
fn verify_signatures(
    doc: &Document,
    ids: &IdIndex,
    response: Node,
    assertion: Node,
    keys: &[PublicKey],
) -> Result<bool, SamlError> {
    if keys.is_empty() {
        return Err(SamlError::Settings(
            "No IdP certificate is configured".into(),
        ));
    }
    let mut response_signed = false;
    let mut assertion_signed = false;
    for signature in doc
        .descendants()
        .filter(|n| xml::is(*n, NS_DSIG, "Signature"))
    {
        let parent = signature.parent_element().map(|p| p.id());
        let whose = if parent == Some(response.id()) && !response_signed {
            "response"
        } else if parent == Some(assertion.id()) && !assertion_signed {
            "assertion"
        } else {
            return Err(SamlError::Signature(
                "a signature is somewhere other than on the response or the assertion".into(),
            ));
        };
        let signed = dsig::verify(doc, signature, ids, keys)
            .map_err(|why| SamlError::Signature(format!("the {whose}'s signature: {why}")))?;
        if whose == "response" && signed == response.id() {
            response_signed = true;
        } else if whose == "assertion" && signed == assertion.id() {
            assertion_signed = true;
        } else {
            return Err(SamlError::Signature(
                "a signature does not cover the element holding it".into(),
            ));
        }
    }
    if !response_signed && !assertion_signed {
        return Err(SamlError::Signature(
            "neither the response nor the assertion is signed".into(),
        ));
    }
    Ok(assertion_signed)
}

/// The response's and the verified assertion's checks, and the assertion's
/// contents.
fn read(
    response: Node,
    assertion: Node,
    expect: &Expect,
    assertion_signed: bool,
) -> Result<Assertion, SamlError> {
    if !same(
        response.attribute("InResponseTo").unwrap_or_default(),
        expect.request_id,
    ) {
        return Err(invalid(
            "it does not answer this sign-in's request (InResponseTo); IdP-initiated \
             sign-in is not supported",
        ));
    }
    if let Some(destination) = response.attribute("Destination") {
        if !same(destination, expect.acs_url) {
            return Err(invalid(
                "it was sent to another address (Destination) than this sign-in's",
            ));
        }
    }
    check_issuer(response, expect, false)?;
    if let Some(issued) = time_attribute(response, "IssueInstant")? {
        if issued > expect.now + CLOCK_SKEW {
            return Err(SamlError::Time(
                "it was issued in the future (check this computer's clock)".into(),
            ));
        }
    }

    // From here on, only the verified assertion.
    if assertion.attribute("Version") != Some("2.0") {
        return Err(malformed("the assertion is not SAML 2.0"));
    }
    let id = xml::id_of(assertion)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| malformed("the assertion has no ID"))?
        .to_owned();
    check_issuer(assertion, expect, true)?;
    if let Some(issued) = time_attribute(assertion, "IssueInstant")? {
        if issued > expect.now + CLOCK_SKEW {
            return Err(SamlError::Time(
                "the assertion was issued in the future (check this computer's clock)".into(),
            ));
        }
    }
    let subject = xml::only_child(assertion, NS_ASSERTION, "Subject")
        .map_err(malformed)?
        .ok_or_else(|| invalid("the assertion has no subject"))?;
    let name_id_node = xml::only_child(subject, NS_ASSERTION, "NameID")
        .map_err(malformed)?
        .ok_or_else(|| invalid("the assertion's subject has no NameID"))?;
    let name_id = xml::text_of(name_id_node).map_err(malformed)?;
    let name_id = name_id.trim();
    if name_id.is_empty() || name_id.chars().count() > 256 || name_id.chars().any(char::is_control)
    {
        return Err(invalid(
            "the assertion's NameID is empty, too long or not plain text",
        ));
    }
    let mut confirmed: Option<OffsetDateTime> = None;
    for confirmation in xml::children(subject, NS_ASSERTION, "SubjectConfirmation") {
        if let Some(until) = confirmation_holds(confirmation, expect)? {
            confirmed = Some(until);
            break;
        }
    }
    let confirmed = confirmed.ok_or_else(|| {
        invalid(
            "no bearer confirmation of the subject names this sign-in (its Recipient, \
             InResponseTo or NotOnOrAfter)",
        )
    })?;

    let conditions = xml::only_child(assertion, NS_ASSERTION, "Conditions")
        .map_err(malformed)?
        .ok_or_else(|| invalid("the assertion has no conditions"))?;
    if let Some(from) = time_attribute(conditions, "NotBefore")? {
        if expect.now + CLOCK_SKEW < from {
            return Err(SamlError::Time(
                "the assertion is not valid yet (check this computer's clock)".into(),
            ));
        }
    }
    let mut valid_until = confirmed;
    if let Some(until) = time_attribute(conditions, "NotOnOrAfter")? {
        if expect.now >= until + CLOCK_SKEW {
            return Err(SamlError::Time(
                "the assertion has expired (check this computer's clock)".into(),
            ));
        }
        valid_until = valid_until.min(until);
    }
    let restrictions: Vec<Node> =
        xml::children(conditions, NS_ASSERTION, "AudienceRestriction").collect();
    if restrictions.is_empty() {
        return Err(invalid("the assertion names no audience"));
    }
    for restriction in restrictions {
        let mut ours = false;
        for audience in xml::children(restriction, NS_ASSERTION, "Audience") {
            if same(
                &xml::text_of(audience).map_err(malformed)?,
                expect.sp_entity_id,
            ) {
                ours = true;
            }
        }
        if !ours {
            return Err(invalid(
                "the assertion is meant for another application (its audience is not this \
                 recorder's SP entity ID)",
            ));
        }
    }

    let statement = xml::children(assertion, NS_ASSERTION, "AuthnStatement")
        .next()
        .ok_or_else(|| invalid("the assertion has no authentication statement"))?;
    let session_not_on_or_after = time_attribute(statement, "SessionNotOnOrAfter")?;
    if session_not_on_or_after.is_some_and(|end| end <= expect.now) {
        return Err(SamlError::Time(
            "the IdP's session for this sign-in has already ended".into(),
        ));
    }
    let authn_context = xml::only_child(statement, NS_ASSERTION, "AuthnContext")
        .map_err(malformed)?
        .and_then(|context| {
            xml::only_child(context, NS_ASSERTION, "AuthnContextClassRef")
                .ok()
                .flatten()
        })
        .and_then(|class| xml::text_of(class).ok())
        .map(|class| clean(&class, 256))
        .unwrap_or_default();

    Ok(Assertion {
        id,
        name_id: name_id.to_owned(),
        name_id_format: clean(name_id_node.attribute("Format").unwrap_or_default(), 256),
        attributes: attributes_of(assertion)?,
        authn_context,
        session_not_on_or_after,
        valid_until,
        assertion_signed,
    })
}

#[cfg(test)]
#[path = "response_tests.rs"]
mod tests;
