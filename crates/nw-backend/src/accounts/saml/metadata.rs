//! The IdP's metadata: pasted, or read from its `https://` metadata address,
//! for its entity ID, its sign-in address (HTTP-Redirect) and its signing
//! certificates. Nothing is saved here: the admin sees what was found and
//! saves it.
//!
//! The metadata's own signature is not checked; it is trusted as the
//! admin's choice, over a certificate-checked HTTPS connection (public
//! authorities, a CA file or a pinned SHA-256 fingerprint: the directory's
//! rules, [`crate::accounts::directory::tls`]). Redirects are not followed.

use std::time::Duration;

use roxmltree::Node;

use super::request::HTTP_REDIRECT;
use super::x509::{self, Certificate};
use super::xml::{self, NS_DSIG, NS_METADATA, NS_PROTOCOL};
use super::SamlError;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const WHOSE: &str = "The IdP metadata server's";

/// What an IdP's metadata says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdpMetadata {
    pub entity_id: String,
    /// The HTTP-Redirect `SingleSignOnService` address.
    pub sso_url: String,
    pub certificates: Vec<Certificate>,
    /// Things the admin may want to know (no HTTP-Redirect sign-in, …).
    pub warnings: Vec<String>,
}

fn entity_of<'a, 'input>(root: Node<'a, 'input>) -> Result<Node<'a, 'input>, String> {
    if xml::is(root, NS_METADATA, "EntityDescriptor") {
        return Ok(root);
    }
    if xml::is(root, NS_METADATA, "EntitiesDescriptor") {
        let idps: Vec<Node> = root
            .descendants()
            .filter(|n| xml::is(*n, NS_METADATA, "EntityDescriptor"))
            .filter(|n| {
                xml::children(*n, NS_METADATA, "IDPSSODescriptor")
                    .next()
                    .is_some()
            })
            .collect();
        return match idps.as_slice() {
            [one] => Ok(*one),
            [] => Err("the metadata describes no IdP".into()),
            _ => Err("the metadata describes several IdPs; paste the one to use".into()),
        };
    }
    Err("this is not SAML metadata (no EntityDescriptor)".into())
}

/// The IdP described by `text` (metadata XML).
pub fn parse(text: &str) -> Result<IdpMetadata, String> {
    let doc = xml::parse(text.trim())?;
    let entity = entity_of(doc.root_element())?;
    let entity_id = entity
        .attribute("entityID")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("the metadata has no entityID")?
        .to_owned();
    let idp = xml::children(entity, NS_METADATA, "IDPSSODescriptor")
        .find(|d| {
            d.attribute("protocolSupportEnumeration")
                .unwrap_or_default()
                .split_whitespace()
                .any(|p| p == NS_PROTOCOL)
        })
        .ok_or("the metadata has no SAML 2.0 IdP (IDPSSODescriptor)")?;
    let mut warnings = Vec::new();
    let services: Vec<Node> = xml::children(idp, NS_METADATA, "SingleSignOnService").collect();
    let sso_url = services
        .iter()
        .find(|s| s.attribute("Binding") == Some(HTTP_REDIRECT))
        .and_then(|s| s.attribute("Location"))
        .map(|l| l.trim().to_owned())
        .unwrap_or_default();
    if sso_url.is_empty() {
        warnings.push(
            "The IdP offers no HTTP-Redirect sign-in address, which NeuroWatch uses; enter \
             its sign-in address yourself."
                .into(),
        );
    }
    let mut certificates: Vec<Certificate> = Vec::new();
    for key in xml::children(idp, NS_METADATA, "KeyDescriptor") {
        // `use` absent means both signing and encryption.
        if key.attribute("use").is_some_and(|u| u != "signing") {
            continue;
        }
        for data in key
            .descendants()
            .filter(|n| xml::is(*n, NS_DSIG, "X509Certificate"))
        {
            let text = xml::text_of(data)?;
            for certificate in x509::parse_text(&text)? {
                if !certificates.iter().any(|c| c.der == certificate.der) {
                    certificates.push(certificate);
                }
            }
        }
    }
    if certificates.is_empty() {
        return Err("the metadata has no signing certificate".into());
    }
    if certificates.len() > x509::MAX_CERTIFICATES {
        return Err(format!(
            "the metadata has more than {} signing certificates",
            x509::MAX_CERTIFICATES
        ));
    }
    if idp.attribute("WantAuthnRequestsSigned") == Some("true") {
        warnings.push(
            "The IdP asks for signed sign-in requests, which NeuroWatch does not send; turn \
             that off for this application at the IdP."
                .into(),
        );
    }
    Ok(IdpMetadata {
        entity_id,
        sso_url,
        certificates,
        warnings,
    })
}

/// The TLS error in `error`, if any (wrapped in I/O errors).
fn rustls_error_in<'a>(
    error: &'a (dyn std::error::Error + 'static),
    depth: usize,
) -> Option<&'a rustls::Error> {
    if let Some(problem) = error.downcast_ref::<rustls::Error>() {
        return Some(problem);
    }
    let inner: &(dyn std::error::Error + 'static) =
        error.downcast_ref::<std::io::Error>()?.get_ref()?;
    if depth == 0 {
        return None;
    }
    rustls_error_in(inner, depth - 1)
}

fn http_error(error: &reqwest::Error) -> SamlError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(problem) = rustls_error_in(current, 4) {
            return SamlError::Tls(
                crate::accounts::directory::tls::certificate_problem(problem, WHOSE)
                    .unwrap_or_else(|| {
                        format!("The secure connection to the metadata address failed: {problem}")
                    }),
            );
        }
        source = current.source();
    }
    if error.is_timeout() {
        SamlError::Unreachable("it did not answer in time".into())
    } else if error.is_connect() {
        SamlError::Unreachable(
            "could not connect (check the address and this computer's network)".into(),
        )
    } else {
        SamlError::Unreachable("the request failed".into())
    }
}

/// The metadata at `url` (`https://` only), read with the certificate trust
/// of `ca_file` or `fingerprint`.
pub async fn fetch(url: &str, ca_file: &str, fingerprint: &str) -> Result<String, SamlError> {
    let parsed = super::https_url(url, "The metadata address").map_err(SamlError::Settings)?;
    let (ca, pin) = (ca_file.trim().to_owned(), fingerprint.trim().to_owned());
    // Reads the CA file: off the async workers.
    let tls = tokio::task::spawn_blocking(move || {
        crate::accounts::directory::tls::client_config_of(&ca, &pin)
    })
    .await
    .map_err(|_| SamlError::Settings("TLS could not be set up".into()))?
    .map_err(SamlError::Settings)?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("NeuroWatch/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| SamlError::Settings("The HTTPS client could not be set up".into()))?;
    let mut response = client
        .get(parsed)
        .header(
            "Accept",
            "application/samlmetadata+xml, application/xml, text/xml",
        )
        .send()
        .await
        .map_err(|e| http_error(&e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(SamlError::Metadata(format!(
            "the metadata address answered HTTP {}",
            status.as_u16()
        )));
    }
    if response
        .content_length()
        .is_some_and(|length| length > xml::MAX_XML as u64)
    {
        return Err(SamlError::Metadata("the metadata is too large".into()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| http_error(&e))? {
        if bytes.len() + chunk.len() > xml::MAX_XML {
            return Err(SamlError::Metadata("the metadata is too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes)
        .map_err(|_| SamlError::Metadata("the metadata is not UTF-8 text".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::saml::testkit::{idp_metadata, Signer};

    #[test]
    fn the_entity_sso_address_and_signing_certificates_are_read() {
        let (a, b) = (Signer::rsa(), Signer::p256());
        let text = idp_metadata(
            "https://idp.example.com/entity",
            "https://idp.example.com/sso",
            &[&a.pem, &b.pem],
        );
        let found = parse(&text).unwrap();
        assert_eq!(found.entity_id, "https://idp.example.com/entity");
        assert_eq!(found.sso_url, "https://idp.example.com/sso");
        assert_eq!(found.certificates.len(), 2, "the encryption key is skipped");
        assert!(found.warnings.is_empty());
        // In an EntitiesDescriptor too.
        let wrapped = format!(
            "<md:EntitiesDescriptor xmlns:md=\"{NS_METADATA}\">{}</md:EntitiesDescriptor>",
            text.trim_start_matches("<?xml version=\"1.0\"?>")
        );
        assert_eq!(parse(&wrapped).unwrap().entity_id, found.entity_id);
    }

    #[test]
    fn unusable_metadata_is_refused_or_warned_about() {
        let pem = Signer::rsa().pem;
        let good = idp_metadata("urn:idp", "https://idp.example.com/sso", &[&pem]);
        for (text, says) in [
            ("<x/>".to_owned(), "not SAML metadata"),
            (good.replace("entityID=\"urn:idp\"", ""), "entityID"),
            (good.replace(NS_PROTOCOL, "urn:other"), "IDPSSODescriptor"),
            (
                idp_metadata("urn:idp", "https://idp.example.com/sso", &[]),
                "no signing certificate",
            ),
            (
                format!("<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]>{good}"),
                "DTD",
            ),
        ] {
            let error = parse(&text).unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
        let no_redirect = good.replace(HTTP_REDIRECT, "urn:other-binding");
        let found = parse(&no_redirect).unwrap();
        assert!(found.sso_url.is_empty());
        assert!(found.warnings[0].contains("HTTP-Redirect"));
        let signed_requests = good.replace(
            "<md:IDPSSODescriptor ",
            "<md:IDPSSODescriptor WantAuthnRequestsSigned=\"true\" ",
        );
        assert!(parse(&signed_requests).unwrap().warnings[0].contains("signed sign-in"));
    }

    #[tokio::test]
    async fn only_https_metadata_addresses_are_fetched() {
        for url in ["http://idp.example.com/metadata", "ftp://x", "not a url"] {
            let error = fetch(url, "", "").await.unwrap_err();
            assert_eq!(error.reason(), "saml_settings", "{url}");
        }
    }
}
