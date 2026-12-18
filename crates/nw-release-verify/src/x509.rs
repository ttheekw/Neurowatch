//! X.509 certificates: parsing, extensions and chain checks.

use crate::crypto::{PublicKey, SigAlg};
use crate::der::{self, oid, tag, DerError, DerResult, Reader};
use crate::time;

/// One certificate extension.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Extension<'a> {
    pub oid: &'a [u8],
    pub critical: bool,
    /// The contents of `extnValue` (the extension's own DER, or raw bytes).
    pub value: &'a [u8],
}

/// The parts of a certificate this crate checks.
#[derive(Debug, Clone)]
pub(crate) struct Certificate<'a> {
    pub tbs: &'a [u8],
    pub sig_alg: SigAlg,
    pub signature: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    pub spki: &'a [u8],
    pub extensions: Vec<Extension<'a>>,
}

fn read_time(reader: &mut Reader<'_>) -> DerResult<i64> {
    let tlv = reader.any()?;
    time::from_der(tlv.tag, tlv.value).ok_or(DerError("invalid certificate time"))
}

impl<'a> Certificate<'a> {
    pub fn parse(der_bytes: &'a [u8]) -> DerResult<Self> {
        let outer = der::single(der_bytes, tag::SEQUENCE)?;
        let mut reader = outer.reader();
        let tbs = reader.read(tag::SEQUENCE)?;
        let alg = reader.read(tag::SEQUENCE)?;
        let signature = reader.read(tag::BIT_STRING)?.bit_string()?;
        reader.finish()?;
        let sig_alg = SigAlg::from_algorithm_identifier(&alg, None)?;

        let mut t = tbs.reader();
        if let Some(version) = t.optional(tag::context(0))? {
            let number = der::single(version.value, tag::INTEGER)?;
            if number.value != [2] {
                return Err(DerError("not an X.509 v3 certificate"));
            }
        }
        t.read(tag::INTEGER)?;
        let inner_alg = t.read(tag::SEQUENCE)?;
        if inner_alg.raw != alg.raw {
            return Err(DerError("the certificate names two signature algorithms"));
        }
        let issuer = t.read(tag::SEQUENCE)?.raw;
        let validity = t.read(tag::SEQUENCE)?;
        let mut v = validity.reader();
        let not_before = read_time(&mut v)?;
        let not_after = read_time(&mut v)?;
        v.finish()?;
        let subject = t.read(tag::SEQUENCE)?.raw;
        let spki = t.read(tag::SEQUENCE)?.raw;
        t.optional(tag::context_primitive(1))?;
        t.optional(tag::context_primitive(2))?;
        let mut extensions: Vec<Extension<'a>> = Vec::new();
        if let Some(wrapper) = t.optional(tag::context(3))? {
            let list = der::single(wrapper.value, tag::SEQUENCE)?;
            let mut list = list.reader();
            while !list.is_empty() {
                let ext = list.read(tag::SEQUENCE)?;
                let mut e = ext.reader();
                let id = e.read(tag::OID)?.value;
                let critical = match e.optional(tag::BOOLEAN)? {
                    Some(flag) => match flag.value {
                        [0xff] => true,
                        // DER never encodes the default (FALSE).
                        _ => return Err(DerError("invalid critical flag")),
                    },
                    None => false,
                };
                let value = e.read(tag::OCTET_STRING)?.value;
                e.finish()?;
                if extensions.iter().any(|seen| seen.oid == id) {
                    return Err(DerError("a certificate extension appears twice"));
                }
                extensions.push(Extension {
                    oid: id,
                    critical,
                    value,
                });
            }
        }
        t.finish()?;

        Ok(Self {
            tbs: tbs.raw,
            sig_alg,
            signature,
            issuer,
            subject,
            not_before,
            not_after,
            spki,
            extensions,
        })
    }

    pub fn extension(&self, id: &[u8]) -> Option<&Extension<'a>> {
        self.extensions.iter().find(|ext| ext.oid == id)
    }

    pub fn public_key(&self) -> DerResult<PublicKey> {
        PublicKey::from_spki(self.spki)
    }

    pub fn is_valid_at(&self, at: i64) -> bool {
        self.not_before <= at && at <= self.not_after
    }

    pub fn is_self_issued(&self) -> bool {
        self.issuer == self.subject
    }

    /// Whether `issuer` issued and signed this certificate.
    pub fn is_signed_by(&self, issuer: &Certificate<'_>) -> bool {
        self.issuer == issuer.subject
            && issuer
                .public_key()
                .is_ok_and(|key| key.verify(self.sig_alg, self.tbs, self.signature))
    }

    /// The subject alternative names, as (tag, contents) pairs.
    pub fn subject_alt_names(&self) -> DerResult<Vec<(u8, &'a [u8])>> {
        let Some(ext) = self.extension(oid::SUBJECT_ALT_NAME) else {
            return Ok(Vec::new());
        };
        let names = der::single(ext.value, tag::SEQUENCE)?;
        let mut reader = names.reader();
        let mut out = Vec::new();
        while !reader.is_empty() {
            let name = reader.any()?;
            out.push((name.tag, name.value));
        }
        Ok(out)
    }

    /// Whether the key usage allows digital signatures.
    pub fn allows_digital_signature(&self) -> DerResult<bool> {
        let Some(ext) = self.extension(oid::KEY_USAGE) else {
            return Ok(false);
        };
        let bits = der::single(ext.value, tag::BIT_STRING)?;
        // The first content byte counts unused bits; digitalSignature is bit 0.
        Ok(bits.value.get(1).is_some_and(|first| first & 0x80 != 0))
    }

    /// Whether the extended key usage includes `purpose`.
    pub fn has_extended_key_usage(&self, purpose: &[u8]) -> DerResult<bool> {
        let Some(ext) = self.extension(oid::EXT_KEY_USAGE) else {
            return Ok(false);
        };
        let list = der::single(ext.value, tag::SEQUENCE)?;
        let mut reader = list.reader();
        while !reader.is_empty() {
            if reader.read(tag::OID)?.value == purpose {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether basic constraints mark this certificate as a CA.
    pub fn is_ca(&self) -> DerResult<bool> {
        let Some(ext) = self.extension(oid::BASIC_CONSTRAINTS) else {
            return Ok(false);
        };
        let constraints = der::single(ext.value, tag::SEQUENCE)?;
        let mut reader = constraints.reader();
        Ok(reader
            .optional(tag::BOOLEAN)?
            .is_some_and(|flag| flag.value == [0xff]))
    }
}

/// Walks from `start` up through `chain` (certificates of one trusted
/// authority, in any order). `start` must be signed by one of them, and every
/// certificate on the way must be valid at `at`. Returns why not otherwise.
pub(crate) fn chains_to<'a>(
    start: &Certificate<'a>,
    chain: &[Certificate<'a>],
    at: i64,
) -> Result<(), &'static str> {
    if !start.is_valid_at(at) {
        return Err("a certificate was not valid at the signing time");
    }
    let mut current = start.clone();
    let mut linked = false;
    for _ in 0..chain.len() {
        if current.is_self_issued() && linked {
            return Ok(());
        }
        let Some(issuer) = chain.iter().find(|ca| current.is_signed_by(ca)) else {
            break;
        };
        if !issuer.is_valid_at(at) {
            return Err("a certificate authority was not valid at the signing time");
        }
        linked = true;
        if issuer.is_self_issued() {
            return Ok(());
        }
        current = issuer.clone();
    }
    if linked || chain.iter().any(|cert| cert.tbs == start.tbs) {
        // The walk ended on a certificate of the trusted chain, or started on one.
        Ok(())
    } else {
        Err("the certificate was not issued by a trusted authority")
    }
}

/// Reads a PEM `CERTIFICATE` block into DER.
pub(crate) fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let begin = "-----BEGIN CERTIFICATE-----";
    let end = "-----END CERTIFICATE-----";
    let after = pem.trim_start().strip_prefix(begin)?;
    let (body, rest) = after.split_once(end)?;
    if !rest.trim().is_empty() {
        return None;
    }
    let text: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}
