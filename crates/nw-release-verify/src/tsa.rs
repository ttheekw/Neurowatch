//! RFC 3161 timestamps: a CMS `SignedData` over a `TSTInfo` whose message
//! imprint is the digest of the bundle's signature. Sigstore bundles carry the
//! whole `TimeStampResp` (status, then the token); a bare token is accepted
//! too.

use crate::crypto::{HashAlg, SigAlg};
use crate::der::{self, oid, tag, DerError, DerResult, Tlv};
use crate::trust_root::TrustRoot;
use crate::x509::chains_to;
use crate::{time, VerifyError};

fn ts_error(message: impl Into<String>) -> VerifyError {
    VerifyError::Timestamp(message.into())
}

/// The signed parts of a timestamp token.
struct Token<'a> {
    /// The DER `TSTInfo`.
    tst_info: &'a [u8],
    digest_alg: HashAlg,
    /// The signed attributes, re-tagged as the `SET OF` that is signed.
    signed_attributes: Vec<u8>,
    message_digest: &'a [u8],
    sig_alg: SigAlg,
    signature: &'a [u8],
}

/// The values of the attribute `id` in a `SignedAttributes` list.
fn attribute<'a>(attributes: &Tlv<'a>, id: &[u8]) -> DerResult<Option<Tlv<'a>>> {
    let mut reader = attributes.reader();
    let mut found = None;
    while !reader.is_empty() {
        let attribute = reader.read(tag::SEQUENCE)?;
        let mut a = attribute.reader();
        let this = a.read(tag::OID)?;
        let values = a.read(tag::SET)?;
        a.finish()?;
        if this.value == id {
            if found.is_some() {
                return Err(DerError("a signed attribute appears twice"));
            }
            let mut v = values.reader();
            let value = v.any()?;
            v.finish()?;
            found = Some(value);
        }
    }
    Ok(found)
}

/// The timestamp token (a CMS `ContentInfo`) in `data`: either the token
/// itself, or a `TimeStampResp` whose status is granted (0) or granted with
/// modifications (1). The status is not signed: only the token's signature
/// counts, so accepting a bare token weakens nothing.
fn token_of(data: &[u8]) -> DerResult<&[u8]> {
    let outer = der::single(data, tag::SEQUENCE)?;
    let mut reader = outer.reader();
    match reader.peek_tag() {
        // ContentInfo: its content type comes first.
        Some(tag::OID) => Ok(data),
        // TimeStampResp: PKIStatusInfo, then the token.
        Some(tag::SEQUENCE) => {
            let status_info = reader.read(tag::SEQUENCE)?;
            let mut s = status_info.reader();
            let status = s.read(tag::INTEGER)?;
            s.optional(tag::SEQUENCE)?; // statusString
            s.optional(tag::BIT_STRING)?; // failInfo
            s.finish()?;
            if !matches!(status.value, [0 | 1]) {
                return Err(DerError("the timestamp authority did not grant it"));
            }
            let token = reader.read(tag::SEQUENCE)?;
            reader.finish()?;
            Ok(token.raw)
        }
        _ => Err(DerError("neither a timestamp response nor a token")),
    }
}

fn parse_token(token: &[u8]) -> DerResult<Token<'_>> {
    let content_info = der::single(token, tag::SEQUENCE)?;
    let mut ci = content_info.reader();
    if ci.read(tag::OID)?.value != oid::SIGNED_DATA {
        return Err(DerError("not CMS signed data"));
    }
    let explicit = ci.read(tag::context(0))?;
    ci.finish()?;
    let signed_data = der::single(explicit.value, tag::SEQUENCE)?;

    let mut sd = signed_data.reader();
    sd.read(tag::INTEGER)?;
    sd.read(tag::SET)?;
    let encap = sd.read(tag::SEQUENCE)?;
    sd.optional(tag::context(0))?; // certificates: the trust root's are used
    sd.optional(tag::context(1))?; // CRLs
    let signer_infos = sd.read(tag::SET)?;
    sd.finish()?;

    let mut e = encap.reader();
    if e.read(tag::OID)?.value != oid::TST_INFO {
        return Err(DerError("not a timestamp token"));
    }
    let content = e.read(tag::context(0))?;
    e.finish()?;
    let tst_info = der::single(content.value, tag::OCTET_STRING)?.value;

    let mut signers = signer_infos.reader();
    let signer = signers.read(tag::SEQUENCE)?;
    if !signers.is_empty() {
        return Err(DerError("more than one signer"));
    }
    let mut si = signer.reader();
    si.read(tag::INTEGER)?;
    si.any()?; // the signer's identifier: the trust root's key decides
    let digest_alg = HashAlg::from_algorithm_identifier(&si.read(tag::SEQUENCE)?)?;
    let attributes = si.read(tag::context(0))?;
    let sig_alg = SigAlg::from_algorithm_identifier(&si.read(tag::SEQUENCE)?, Some(digest_alg))?;
    let signature = si.read(tag::OCTET_STRING)?.value;
    si.optional(tag::context(1))?;
    si.finish()?;

    let content_type =
        attribute(&attributes, oid::CONTENT_TYPE)?.ok_or(DerError("no content type attribute"))?;
    if content_type.tag != tag::OID || content_type.value != oid::TST_INFO {
        return Err(DerError("the signed content type is not a timestamp"));
    }
    let message_digest = attribute(&attributes, oid::MESSAGE_DIGEST)?
        .ok_or(DerError("no message digest attribute"))?;
    if message_digest.tag != tag::OCTET_STRING {
        return Err(DerError("invalid message digest attribute"));
    }
    let mut signed_attributes = attributes.raw.to_vec();
    if let Some(first) = signed_attributes.first_mut() {
        *first = tag::SET;
    }

    Ok(Token {
        tst_info,
        digest_alg,
        signed_attributes,
        message_digest: message_digest.value,
        sig_alg,
        signature,
    })
}

/// The time and message imprint of a `TSTInfo`.
fn parse_tst_info(tst_info: &[u8]) -> DerResult<(i64, HashAlg, &[u8])> {
    let info = der::single(tst_info, tag::SEQUENCE)?;
    let mut r = info.reader();
    r.read(tag::INTEGER)?;
    r.read(tag::OID)?;
    let imprint = r.read(tag::SEQUENCE)?;
    r.read(tag::INTEGER)?;
    let gen_time = r.read(tag::GENERALIZED_TIME)?;
    // Accuracy, ordering, nonce, TSA name and extensions follow; not needed.

    let mut i = imprint.reader();
    let alg = HashAlg::from_algorithm_identifier(&i.read(tag::SEQUENCE)?)?;
    let hashed = i.read(tag::OCTET_STRING)?.value;
    i.finish()?;
    let at =
        time::from_der(gen_time.tag, gen_time.value).ok_or(DerError("invalid timestamp time"))?;
    Ok((at, alg, hashed))
}

fn unreadable(error: DerError) -> VerifyError {
    ts_error(format!("unreadable timestamp: {error}"))
}

/// Verifies an RFC 3161 timestamp (a `TimeStampResp` or a bare token) over
/// `signature` with the trust root's timestamp authorities, and returns its
/// time.
pub(crate) fn verify(data: &[u8], signature: &[u8], root: &TrustRoot) -> Result<i64, VerifyError> {
    let token = token_of(data).and_then(parse_token).map_err(unreadable)?;
    if token.digest_alg.digest(token.tst_info) != token.message_digest {
        return Err(ts_error(
            "the timestamp's digest does not match its content",
        ));
    }
    let (at, imprint_alg, imprint) = parse_tst_info(token.tst_info).map_err(unreadable)?;
    if imprint_alg.digest(signature) != imprint {
        return Err(ts_error("the timestamp is for another signature"));
    }

    let mut reason = "no timestamp authority was valid at its time";
    for authority in &root.timestamp_authorities {
        if !authority.valid.contains(at) {
            continue;
        }
        let chain = authority.certificates();
        let signer = chain.iter().find(|cert| {
            let Ok(key) = cert.public_key() else {
                return false;
            };
            key.verify(token.sig_alg, &token.signed_attributes, token.signature)
        });
        let Some(signer) = signer else {
            reason = "the timestamp is not signed by a trusted authority";
            continue;
        };
        match chains_to(signer, &chain, at) {
            Ok(()) => return Ok(at),
            Err(why) => reason = why,
        }
    }
    Err(ts_error(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DER element with a short length.
    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag, u8::try_from(content.len()).unwrap()];
        assert!(content.len() < 0x80);
        out.extend_from_slice(content);
        out
    }

    /// A `ContentInfo` shaped like a timestamp token (its contents do not
    /// matter to `token_of`).
    fn token() -> Vec<u8> {
        let mut content = tlv(tag::OID, oid::SIGNED_DATA);
        content.extend(tlv(tag::context(0), &tlv(tag::SEQUENCE, &[])));
        tlv(tag::SEQUENCE, &content)
    }

    /// A `TimeStampResp` with `status` and the given tokens.
    fn response(status: &[u8], tokens: &[&[u8]]) -> Vec<u8> {
        let mut content = tlv(tag::SEQUENCE, &tlv(tag::INTEGER, status));
        for token in tokens {
            content.extend_from_slice(token);
        }
        tlv(tag::SEQUENCE, &content)
    }

    #[test]
    fn reads_responses_and_bare_tokens() {
        let token = token();
        let t = token.as_slice();
        assert_eq!(token_of(t).unwrap(), t);
        // Granted, and granted with modifications.
        for status in [0u8, 1] {
            let data = response(&[status], &[t]);
            assert_eq!(token_of(&data).unwrap(), t);
        }
        // A status text (a SEQUENCE of UTF8String) may follow the status.
        let mut info = tlv(tag::INTEGER, &[0]);
        info.extend(tlv(tag::SEQUENCE, &tlv(tag::UTF8_STRING, b"ok")));
        let mut content = tlv(tag::SEQUENCE, &info);
        content.extend_from_slice(t);
        let data = tlv(tag::SEQUENCE, &content);
        assert_eq!(token_of(&data).unwrap(), t);
    }

    #[test]
    fn refuses_what_is_not_a_granted_token() {
        let token = token();
        let t = token.as_slice();
        let cases: [(&str, Vec<u8>); 10] = [
            ("rejection", response(&[2], &[t])),
            ("waiting", response(&[3], &[t])),
            ("revocation warning", response(&[4], &[t])),
            ("non-minimal status", response(&[0, 0], &[t])),
            ("no token", response(&[0], &[])),
            ("two tokens", response(&[0], &[t, t])),
            ("trailing bytes", [response(&[0], &[t]), vec![0]].concat()),
            (
                "an integer first",
                tlv(tag::SEQUENCE, &tlv(tag::INTEGER, &[0])),
            ),
            ("not a sequence", tlv(tag::SET, t)),
            ("empty", Vec::new()),
        ];
        for (name, data) in cases {
            assert!(token_of(&data).is_err(), "{name}");
        }
    }
}
