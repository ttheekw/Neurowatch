//! What this recorder sends: the `AuthnRequest` of a sign-in (HTTP-Redirect
//! binding: raw DEFLATE, base64, URL-encoded as `SAMLRequest`, with the
//! sign-in's `RelayState`), and its SP metadata for the IdP's admin.
//!
//! The request is not signed (the HTTP-Redirect binding allows it, and the
//! recorder has no SP key to manage); the IdP sends its answer only to the
//! ACS address registered for this SP entity ID, and the answer must carry
//! the request's ID back.

use std::io::Write as _;

use base64::Engine as _;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::xml::{NS_ASSERTION, NS_METADATA, NS_PROTOCOL};

pub const HTTP_POST: &str = "urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST";
pub const HTTP_REDIRECT: &str = "urn:oasis:names:tc:SAML:2.0:bindings:HTTP-Redirect";

/// Text made safe inside an XML attribute or element.
pub fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// A sign-in's request.
pub struct AuthnRequest<'a> {
    /// Its ID (an XML name: starts with `_`).
    pub id: &'a str,
    pub sp_entity_id: &'a str,
    pub acs_url: &'a str,
    pub sso_url: &'a str,
    /// A `NameIDPolicy` format; empty: none asked.
    pub name_id_format: &'a str,
    pub issued: OffsetDateTime,
}

impl AuthnRequest<'_> {
    pub fn xml(&self) -> String {
        let issued = self
            .issued
            .replace_nanosecond(0)
            .unwrap_or(self.issued)
            .format(&Rfc3339)
            .unwrap_or_default();
        let format = if self.name_id_format.trim().is_empty() {
            String::new()
        } else {
            format!(" Format=\"{}\"", escape_xml(self.name_id_format.trim()))
        };
        format!(
            "<samlp:AuthnRequest xmlns:samlp=\"{NS_PROTOCOL}\" xmlns:saml=\"{NS_ASSERTION}\" \
ID=\"{id}\" Version=\"2.0\" IssueInstant=\"{issued}\" Destination=\"{destination}\" \
AssertionConsumerServiceURL=\"{acs}\" ProtocolBinding=\"{HTTP_POST}\">\
<saml:Issuer>{issuer}</saml:Issuer>\
<samlp:NameIDPolicy{format} AllowCreate=\"true\"/></samlp:AuthnRequest>",
            id = escape_xml(self.id),
            destination = escape_xml(self.sso_url),
            acs = escape_xml(self.acs_url),
            issuer = escape_xml(self.sp_entity_id),
        )
    }

    /// The address that sends the browser to the IdP with this request
    /// (`sso_url` with `SAMLRequest` and `RelayState` added).
    pub fn redirect_url(&self, relay_state: &str) -> Result<String, String> {
        let mut deflate =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        deflate
            .write_all(self.xml().as_bytes())
            .map_err(|_| "the sign-in request could not be made".to_owned())?;
        let deflated = deflate
            .finish()
            .map_err(|_| "the sign-in request could not be made".to_owned())?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(deflated);
        let mut url = url::Url::parse(self.sso_url.trim())
            .map_err(|_| "the IdP's sign-in address is not valid".to_owned())?;
        url.query_pairs_mut()
            .append_pair("SAMLRequest", &encoded)
            .append_pair("RelayState", relay_state);
        Ok(url.into())
    }
}

/// This recorder's SP metadata: its entity ID and its ACS address (HTTP-POST).
pub fn sp_metadata(sp_entity_id: &str, acs_url: &str, name_id_format: &str) -> String {
    let format = if name_id_format.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n    <md:NameIDFormat>{}</md:NameIDFormat>",
            escape_xml(name_id_format.trim())
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<md:EntityDescriptor xmlns:md=\"{NS_METADATA}\" entityID=\"{entity}\">\n  \
<md:SPSSODescriptor AuthnRequestsSigned=\"false\" WantAssertionsSigned=\"true\" \
protocolSupportEnumeration=\"{NS_PROTOCOL}\">{format}\n    \
<md:AssertionConsumerService Binding=\"{HTTP_POST}\" Location=\"{acs}\" index=\"0\" isDefault=\"true\"/>\n  \
</md:SPSSODescriptor>\n</md:EntityDescriptor>\n",
        entity = escape_xml(sp_entity_id),
        acs = escape_xml(acs_url),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::saml::xml;

    fn request() -> AuthnRequest<'static> {
        AuthnRequest {
            id: "_abc-123",
            sp_entity_id: "urn:neurowatch:recorder",
            acs_url: "http://127.0.0.1:8485/saml/acs",
            sso_url: "https://idp.example.com/sso?tenant=a&x=1",
            name_id_format: "",
            issued: OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap(),
        }
    }

    #[test]
    fn the_request_names_this_sign_in_and_reads_back() {
        let text = request().xml();
        let doc = xml::parse(&text).unwrap();
        let root = doc.root_element();
        assert!(xml::is(root, NS_PROTOCOL, "AuthnRequest"));
        assert_eq!(root.attribute("ID"), Some("_abc-123"));
        assert_eq!(root.attribute("Version"), Some("2.0"));
        assert_eq!(root.attribute("IssueInstant"), Some("2027-01-15T08:00:00Z"));
        assert_eq!(
            root.attribute("AssertionConsumerServiceURL"),
            Some("http://127.0.0.1:8485/saml/acs")
        );
        assert_eq!(root.attribute("ProtocolBinding"), Some(HTTP_POST));
        assert_eq!(
            root.attribute("Destination"),
            Some("https://idp.example.com/sso?tenant=a&x=1")
        );
        let issuer = xml::children(root, NS_ASSERTION, "Issuer").next().unwrap();
        assert_eq!(xml::text_of(issuer).unwrap(), "urn:neurowatch:recorder");
        let policy = xml::children(root, NS_PROTOCOL, "NameIDPolicy")
            .next()
            .unwrap();
        assert_eq!(policy.attribute("Format"), None);
        let with_format = AuthnRequest {
            name_id_format: "urn:oasis:names:tc:SAML:2.0:nameid-format:persistent",
            ..request()
        };
        assert!(with_format
            .xml()
            .contains("Format=\"urn:oasis:names:tc:SAML:2.0:nameid-format:persistent\""));
    }

    #[test]
    fn the_redirect_deflates_encodes_and_keeps_the_sso_query() {
        let url = request().redirect_url("relay-state-1").unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("idp.example.com"));
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs[0], ("tenant".into(), "a".into()));
        assert_eq!(pairs[1], ("x".into(), "1".into()));
        assert_eq!(pairs[3], ("RelayState".into(), "relay-state-1".into()));
        let deflated = base64::engine::general_purpose::STANDARD
            .decode(&pairs[2].1)
            .unwrap();
        let mut inflated = String::new();
        std::io::Read::read_to_string(
            &mut flate2::read::DeflateDecoder::new(deflated.as_slice()),
            &mut inflated,
        )
        .unwrap();
        assert_eq!(inflated, request().xml());
    }

    #[test]
    fn sp_metadata_names_the_entity_and_the_post_acs() {
        let text = sp_metadata(
            "urn:neurowatch:recorder",
            "http://127.0.0.1:8485/saml/acs",
            "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress",
        );
        let doc = xml::parse(&text).unwrap();
        let root = doc.root_element();
        assert!(xml::is(root, NS_METADATA, "EntityDescriptor"));
        assert_eq!(root.attribute("entityID"), Some("urn:neurowatch:recorder"));
        let acs = doc
            .descendants()
            .find(|n| xml::is(*n, NS_METADATA, "AssertionConsumerService"))
            .unwrap();
        assert_eq!(acs.attribute("Binding"), Some(HTTP_POST));
        assert_eq!(
            acs.attribute("Location"),
            Some("http://127.0.0.1:8485/saml/acs")
        );
        assert!(text.contains("<md:NameIDFormat>urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress</md:NameIDFormat>"));
        // Escaped, never broken by what an admin typed.
        let odd = sp_metadata("urn:a\"><x", "http://127.0.0.1/saml/acs", "");
        assert!(xml::parse(&odd).is_ok());
    }
}
