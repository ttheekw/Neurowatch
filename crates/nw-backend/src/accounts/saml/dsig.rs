//! Enveloped XML Signature verification (`xmldsig#enveloped-signature`) for
//! a SAML `Response` or `Assertion`, with the IdP's configured keys only.
//!
//! A signature is accepted only in this exact shape: a `ds:Signature` that
//! is a direct child of the element it signs, holding `SignedInfo`,
//! `SignatureValue` and at most a `KeyInfo` (which is ignored: keys never
//! come from the message); `SignedInfo` with exclusive canonicalization, one
//! of the allowed signature methods, and exactly one `Reference` whose
//! `URI="#id"` names, uniquely in the whole document, the signature's own
//! parent; that reference's transforms are the enveloped-signature
//! transform and exclusive canonicalization, nothing else. SHA-1 is refused
//! for both signatures and digests.

use base64::Engine as _;
use roxmltree::{Document, Node, NodeId};

use super::c14n::{self, Options};
use super::x509::PublicKey;
use super::xml::{self, IdIndex, NS_DSIG, NS_EXC_C14N};

pub const ENVELOPED: &str = "http://www.w3.org/2000/09/xmldsig#enveloped-signature";
pub const EXC_C14N: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";
pub const EXC_C14N_COMMENTS: &str = "http://www.w3.org/2001/10/xml-exc-c14n#WithComments";

pub const RSA_SHA256: &str = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256";
pub const RSA_SHA384: &str = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha384";
pub const RSA_SHA512: &str = "http://www.w3.org/2001/04/xmldsig-more#rsa-sha512";
pub const ECDSA_SHA256: &str = "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256";
pub const ECDSA_SHA384: &str = "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha384";
const RSA_SHA1: &str = "http://www.w3.org/2000/09/xmldsig#rsa-sha1";
const ECDSA_SHA1: &str = "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha1";

pub const SHA256: &str = "http://www.w3.org/2001/04/xmlenc#sha256";
pub const SHA384: &str = "http://www.w3.org/2001/04/xmldsig-more#sha384";
pub const SHA512: &str = "http://www.w3.org/2001/04/xmlenc#sha512";
const SHA1: &str = "http://www.w3.org/2000/09/xmldsig#sha1";

/// Why a signature was refused (for admins and logs: never key material).
pub type Refused = String;

/// The signature methods accepted, and how each is checked.
#[derive(Debug, Clone, Copy)]
enum Method {
    Rsa(&'static ring::signature::RsaParameters),
    EcP256,
    EcP384,
}

fn method_of(uri: &str) -> Result<Method, Refused> {
    use ring::signature as sig;
    Ok(match uri {
        RSA_SHA256 => Method::Rsa(&sig::RSA_PKCS1_2048_8192_SHA256),
        RSA_SHA384 => Method::Rsa(&sig::RSA_PKCS1_2048_8192_SHA384),
        RSA_SHA512 => Method::Rsa(&sig::RSA_PKCS1_2048_8192_SHA512),
        ECDSA_SHA256 => Method::EcP256,
        ECDSA_SHA384 => Method::EcP384,
        RSA_SHA1 | ECDSA_SHA1 => {
            return Err(
                "it is signed with SHA-1, which is refused; set the provider to \
                        sign with SHA-256"
                    .into(),
            )
        }
        other => {
            return Err(format!(
                "its signature method '{}' is not supported",
                other.chars().take(100).collect::<String>()
            ))
        }
    })
}

fn digest_of(uri: &str) -> Result<&'static ring::digest::Algorithm, Refused> {
    Ok(match uri {
        SHA256 => &ring::digest::SHA256,
        SHA384 => &ring::digest::SHA384,
        SHA512 => &ring::digest::SHA512,
        SHA1 => {
            return Err(
                "its digest is SHA-1, which is refused; set the provider to use \
                        SHA-256"
                    .into(),
            )
        }
        other => {
            return Err(format!(
                "its digest method '{}' is not supported",
                other.chars().take(100).collect::<String>()
            ))
        }
    })
}

/// Whether `key` checks `signature` of `message` with `method`.
fn verify_with(method: Method, key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED};
    match (method, key) {
        (Method::Rsa(params), PublicKey::Rsa { der, .. }) => UnparsedPublicKey::new(params, der)
            .verify(message, signature)
            .is_ok(),
        // XML Signature's ECDSA values are r || s (IEEE P1363), which the
        // FIXED algorithms take as they are.
        (Method::EcP256, PublicKey::EcP256(point)) => {
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
                .verify(message, signature)
                .is_ok()
        }
        (Method::EcP384, PublicKey::EcP384(point)) => {
            UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, point)
                .verify(message, signature)
                .is_ok()
        }
        _ => false,
    }
}

/// The child elements of `node` (comments, text and instructions skipped).
fn elements<'a, 'input>(node: Node<'a, 'input>) -> Vec<Node<'a, 'input>> {
    node.children().filter(Node::is_element).collect()
}

fn decode_base64(text: &str, what: &str) -> Result<Vec<u8>, Refused> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|_| format!("its {what} is not valid base64"))
}

/// The `InclusiveNamespaces PrefixList` inside a transform or
/// canonicalization method.
fn inclusive_prefixes(method: Node) -> Result<Vec<String>, Refused> {
    let mut prefixes = Vec::new();
    for child in elements(method) {
        if !xml::is(child, NS_EXC_C14N, "InclusiveNamespaces") {
            return Err("its canonicalization has parameters that are not supported".into());
        }
        prefixes.extend(c14n::prefix_list(
            child.attribute("PrefixList").unwrap_or_default(),
        ));
    }
    Ok(prefixes)
}

/// What a `Reference` asks for.
struct Reference {
    target: NodeId,
    prefixes: Vec<String>,
    digest: &'static ring::digest::Algorithm,
    value: Vec<u8>,
}

fn reference(reference: Node, ids: &IdIndex, parent: Node) -> Result<Reference, Refused> {
    let uri = reference.attribute("URI").unwrap_or_default();
    let id = uri
        .strip_prefix('#')
        .filter(|id| !id.is_empty())
        .ok_or("its reference must name the signed element by its ID (URI=\"#id\")")?;
    let target = ids
        .get(id)
        .ok_or("its reference names an element that is not in the response")?;
    if target != parent.id() {
        return Err("its reference does not name the element that holds the signature".into());
    }
    let parts = elements(reference);
    let mut parts = parts.into_iter();
    let mut next = parts.next();
    let mut prefixes = Vec::new();
    let mut enveloped = false;
    let mut canonical = false;
    if let Some(transforms) = next.filter(|n| xml::is(*n, NS_DSIG, "Transforms")) {
        let list = elements(transforms);
        if list.is_empty() || list.len() > 2 {
            return Err("its transforms are not the ones SAML uses".into());
        }
        for (index, transform) in list.iter().enumerate() {
            if !xml::is(*transform, NS_DSIG, "Transform") {
                return Err("its transforms are not the ones SAML uses".into());
            }
            match transform.attribute("Algorithm").unwrap_or_default() {
                ENVELOPED if !enveloped && !canonical => {
                    if !elements(*transform).is_empty() {
                        return Err("its transforms are not the ones SAML uses".into());
                    }
                    enveloped = true;
                }
                // Canonicalization comes last. A same-document reference
                // drops comments either way (XML Signature 4.3.3.2).
                EXC_C14N | EXC_C14N_COMMENTS if !canonical && index + 1 == list.len() => {
                    prefixes = inclusive_prefixes(*transform)?;
                    canonical = true;
                }
                other => {
                    return Err(format!(
                        "its transform '{}' is not allowed (only the enveloped signature and \
                         exclusive canonicalization are)",
                        other.chars().take(100).collect::<String>()
                    ))
                }
            }
        }
        next = parts.next();
    }
    if !enveloped {
        return Err("it is not an enveloped signature".into());
    }
    let digest_method = next
        .filter(|n| xml::is(*n, NS_DSIG, "DigestMethod"))
        .ok_or("its reference has no digest method")?;
    let digest = digest_of(digest_method.attribute("Algorithm").unwrap_or_default())?;
    let digest_value = parts
        .next()
        .filter(|n| xml::is(*n, NS_DSIG, "DigestValue"))
        .ok_or("its reference has no digest value")?;
    if parts.next().is_some() {
        return Err("its reference has more than a digest".into());
    }
    let value = decode_base64(&xml::text_of(digest_value)?, "digest")?;
    Ok(Reference {
        target,
        prefixes,
        digest,
        value,
    })
}

/// Check the enveloped signature `signature` (a `ds:Signature` element)
/// against `keys`. `Ok` with the signed element (the signature's parent)
/// when one of the keys made it and the signed element is unchanged.
pub fn verify(
    doc: &Document,
    signature: Node,
    ids: &IdIndex,
    keys: &[PublicKey],
) -> Result<NodeId, Refused> {
    if !xml::is(signature, NS_DSIG, "Signature") {
        return Err("it is not an XML signature".into());
    }
    let parent = signature
        .parent_element()
        .ok_or("the signature is not inside the element it signs")?;
    let parts = elements(signature);
    let (signed_info, signature_value) = match parts.as_slice() {
        [info, value] => (*info, *value),
        [info, value, key_info] if xml::is(*key_info, NS_DSIG, "KeyInfo") => (*info, *value),
        _ => return Err("its parts are not the ones an XML signature has".into()),
    };
    if !xml::is(signed_info, NS_DSIG, "SignedInfo")
        || !xml::is(signature_value, NS_DSIG, "SignatureValue")
    {
        return Err("its parts are not the ones an XML signature has".into());
    }
    let info = elements(signed_info);
    let (canonicalization, method, reference_node) = match info.as_slice() {
        [c, m, r] => (*c, *m, *r),
        _ => return Err("it must sign exactly one element".into()),
    };
    if !xml::is(canonicalization, NS_DSIG, "CanonicalizationMethod")
        || !xml::is(method, NS_DSIG, "SignatureMethod")
        || !xml::is(reference_node, NS_DSIG, "Reference")
    {
        return Err("its signed information is not in the expected form".into());
    }
    let with_comments = match canonicalization.attribute("Algorithm").unwrap_or_default() {
        EXC_C14N => false,
        EXC_C14N_COMMENTS => true,
        other => {
            return Err(format!(
                "its canonicalization '{}' is not supported (only exclusive canonicalization is)",
                other.chars().take(100).collect::<String>()
            ))
        }
    };
    let info_prefixes = inclusive_prefixes(canonicalization)?;
    let method = method_of(method.attribute("Algorithm").unwrap_or_default())?;
    let reference = reference(reference_node, ids, parent)?;

    // The signed element, without this signature, as canonical bytes.
    let target = doc
        .get_node(reference.target)
        .ok_or("its reference names nothing")?;
    let signed = c14n::canonicalize(
        doc,
        target,
        &Options {
            with_comments: false,
            inclusive_prefixes: reference.prefixes,
            exclude: Some(signature.id()),
        },
    )?;
    let digest = ring::digest::digest(reference.digest, signed.as_bytes());
    if digest.as_ref() != reference.value.as_slice() {
        return Err(
            "the signed element was changed after it was signed (its digest is wrong)".into(),
        );
    }
    let info_bytes = c14n::canonicalize(
        doc,
        signed_info,
        &Options {
            with_comments,
            inclusive_prefixes: info_prefixes,
            exclude: None,
        },
    )?;
    let value = decode_base64(&xml::text_of(signature_value)?, "signature value")?;
    if keys
        .iter()
        .any(|key| verify_with(method, key, info_bytes.as_bytes(), &value))
    {
        Ok(target.id())
    } else {
        Err("its signature was not made with any of the provider's certificates".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::saml::testkit::{self, SignOptions, Signer};
    use crate::accounts::saml::x509;

    const DOC: &str = "<root xmlns=\"urn:r\" xmlns:x=\"urn:x\"><item ID=\"_a1\">\
<!--sig:item--><x:value Attr=\"v\">hello</x:value></item></root>";

    fn keys(signer: &Signer) -> Vec<PublicKey> {
        x509::parse_text(&signer.pem)
            .unwrap()
            .into_iter()
            .map(|c| c.key)
            .collect()
    }

    fn check(xml: &str, keys: &[PublicKey]) -> Result<NodeId, Refused> {
        let doc = xml::parse(xml).unwrap();
        let ids = IdIndex::of(&doc).unwrap();
        let signature = doc
            .descendants()
            .find(|n| xml::is(*n, NS_DSIG, "Signature"))
            .unwrap();
        verify(&doc, signature, &ids, keys)
    }

    #[test]
    fn every_supported_algorithm_verifies() {
        for (signer, methods) in [
            (Signer::rsa(), &[RSA_SHA256, RSA_SHA384, RSA_SHA512][..]),
            (Signer::p256(), &[ECDSA_SHA256][..]),
            (Signer::p384(), &[ECDSA_SHA384][..]),
        ] {
            for method in methods {
                for digest in [SHA256, SHA384, SHA512] {
                    let options = SignOptions {
                        method,
                        digest,
                        ..SignOptions::default()
                    };
                    let signed = testkit::sign(DOC, "item", "_a1", &signer, &options);
                    let target = check(&signed, &keys(&signer)).unwrap();
                    let doc = xml::parse(&signed).unwrap();
                    assert_eq!(
                        doc.get_node(target).unwrap().attribute("ID"),
                        Some("_a1"),
                        "{method} {digest}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_changed_element_or_signature_is_refused() {
        let signer = Signer::rsa();
        let signed = testkit::sign(DOC, "item", "_a1", &signer, &SignOptions::default());
        let changed = signed.replace(">hello<", ">hellp<");
        assert!(check(&changed, &keys(&signer))
            .unwrap_err()
            .contains("digest"));
        let changed = signed.replace("Attr=\"v\"", "Attr=\"w\"");
        assert!(check(&changed, &keys(&signer))
            .unwrap_err()
            .contains("digest"));
        // Another IdP's key.
        let error = check(&signed, &keys(&Signer::p256())).unwrap_err();
        assert!(error.contains("certificates"), "{error}");
        // One of several keys (a rotation) is enough.
        let mut both = keys(&Signer::p256());
        both.extend(keys(&signer));
        assert!(check(&signed, &both).is_ok());
        // A changed signature value.
        let doc = xml::parse(&signed).unwrap();
        let value = doc
            .descendants()
            .find(|n| n.tag_name().name() == "SignatureValue")
            .and_then(|n| n.text())
            .unwrap()
            .to_owned();
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(value.replace(['\n', ' '], ""))
            .unwrap();
        bytes[10] ^= 1;
        let flipped = signed.replace(
            &value,
            &base64::engine::general_purpose::STANDARD.encode(bytes),
        );
        assert!(check(&flipped, &keys(&signer))
            .unwrap_err()
            .contains("certificates"));
    }

    #[test]
    fn sha1_and_unknown_algorithms_are_refused() {
        let signer = Signer::rsa();
        for (options, says) in [
            (
                SignOptions {
                    method: RSA_SHA1,
                    ..SignOptions::default()
                },
                "SHA-1",
            ),
            (
                SignOptions {
                    digest: SHA1,
                    ..SignOptions::default()
                },
                "SHA-1",
            ),
            (
                SignOptions {
                    method: "http://www.w3.org/2000/09/xmldsig#dsa-sha1",
                    ..SignOptions::default()
                },
                "not supported",
            ),
            (
                SignOptions {
                    canonicalization: "http://www.w3.org/TR/2001/REC-xml-c14n-20010315",
                    ..SignOptions::default()
                },
                "not supported",
            ),
            (
                SignOptions {
                    transforms: &[ENVELOPED, "http://www.w3.org/TR/1999/REC-xslt-19991116"],
                    ..SignOptions::default()
                },
                "not allowed",
            ),
            (
                SignOptions {
                    transforms: &[EXC_C14N],
                    ..SignOptions::default()
                },
                "enveloped",
            ),
            (
                SignOptions {
                    transforms: &[EXC_C14N, ENVELOPED],
                    ..SignOptions::default()
                },
                "not allowed",
            ),
        ] {
            let signed = testkit::sign(DOC, "item", "_a1", &signer, &options);
            let error = check(&signed, &keys(&signer)).unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
    }

    #[test]
    fn ecdsa_with_the_wrong_curve_or_an_rsa_key_does_not_verify() {
        let p256 = Signer::p256();
        let signed = testkit::sign(
            DOC,
            "item",
            "_a1",
            &p256,
            &SignOptions {
                method: ECDSA_SHA256,
                ..SignOptions::default()
            },
        );
        assert!(check(&signed, &keys(&p256)).is_ok());
        assert!(check(&signed, &keys(&Signer::p384())).is_err());
        assert!(check(&signed, &keys(&Signer::rsa())).is_err());
    }

    #[test]
    fn the_reference_must_name_the_signatures_own_parent() {
        let signer = Signer::rsa();
        // The signature placed in another element than the one it signs.
        let xml = "<root xmlns=\"urn:r\"><item ID=\"_a1\"><v>x</v></item>\
<other ID=\"_b2\"><!--sig:other--></other></root>";
        let signed = testkit::sign_reference(xml, "other", "_a1", &signer, &SignOptions::default());
        let error = check(&signed, &keys(&signer)).unwrap_err();
        assert!(error.contains("holds the signature"), "{error}");
        // An empty URI (the whole document) or an unknown ID.
        for uri in ["", "#", "#_nope", "_a1"] {
            let signed = testkit::sign(DOC, "item", "_a1", &signer, &SignOptions::default())
                .replace("URI=\"#_a1\"", &format!("URI=\"{uri}\""));
            assert!(check(&signed, &keys(&signer)).is_err(), "{uri}");
        }
    }

    #[test]
    fn inclusive_prefixes_and_comments_in_signed_info_are_honoured() {
        let signer = Signer::rsa();
        let xml = "<root xmlns=\"urn:r\" xmlns:xs=\"urn:xs\"><item ID=\"_a1\"><!--sig:item-->\
<v type=\"xs:string\">x</v></item></root>";
        let options = SignOptions {
            prefix_list: Some("xs"),
            ..SignOptions::default()
        };
        let signed = testkit::sign(xml, "item", "_a1", &signer, &options);
        assert!(check(&signed, &keys(&signer)).is_ok());
        // Dropping the list changes what is digested.
        let dropped = signed.replace(" PrefixList=\"xs\"", " PrefixList=\"\"");
        assert!(check(&dropped, &keys(&signer))
            .unwrap_err()
            .contains("digest"));
        let with_comments = SignOptions {
            canonicalization: EXC_C14N_COMMENTS,
            ..SignOptions::default()
        };
        let signed = testkit::sign(DOC, "item", "_a1", &signer, &with_comments);
        assert!(check(&signed, &keys(&signer)).is_ok());
    }

    #[test]
    fn extra_parts_or_references_are_refused() {
        let signer = Signer::rsa();
        let signed = testkit::sign(DOC, "item", "_a1", &signer, &SignOptions::default());
        let object = signed.replace(
            "</ds:Signature>",
            "<ds:Object><x>wrapped</x></ds:Object></ds:Signature>",
        );
        assert!(check(&object, &keys(&signer))
            .unwrap_err()
            .contains("parts"));
        let two = signed.replace(
            "</ds:SignedInfo>",
            "<ds:Reference URI=\"#_a1\"/></ds:SignedInfo>",
        );
        assert!(check(&two, &keys(&signer))
            .unwrap_err()
            .contains("exactly one"));
    }
}
