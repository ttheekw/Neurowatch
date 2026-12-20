//! The IdP's signing certificates: read from PEM or base64 DER (as metadata
//! carries them) without any C library, for their public key, validity and
//! subject.
//!
//! Only what verifying a signature needs is read: the certificate's
//! SubjectPublicKeyInfo (RSA of 2048 bits or more, or ECDSA on P-256 or
//! P-384), its validity dates and its subject's common name for display.
//! The certificate's own signature is not checked: SAML trusts the
//! certificate the admin configured, not who issued it.

use base64::Engine as _;
use time::OffsetDateTime;

/// At most this many certificates (the current one and the next, during a
/// rotation, and a few more).
pub const MAX_CERTIFICATES: usize = 8;
/// The largest certificate read.
const MAX_DER: usize = 16 * 1024;

const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];

/// A public key a signature can be checked with.
#[derive(Clone, PartialEq, Eq)]
pub enum PublicKey {
    /// The DER `RSAPublicKey` and the modulus' size in bits.
    Rsa { der: Vec<u8>, bits: usize },
    /// An uncompressed P-256 point.
    EcP256(Vec<u8>),
    /// An uncompressed P-384 point.
    EcP384(Vec<u8>),
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

impl PublicKey {
    /// "RSA 2048", "ECDSA P-256".
    pub fn describe(&self) -> String {
        match self {
            Self::Rsa { bits, .. } => format!("RSA {bits}"),
            Self::EcP256(_) => "ECDSA P-256".into(),
            Self::EcP384(_) => "ECDSA P-384".into(),
        }
    }
}

/// A certificate as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Certificate {
    pub der: Vec<u8>,
    pub key: PublicKey,
    pub not_before: OffsetDateTime,
    pub not_after: OffsetDateTime,
    /// The subject's common name, if it has one.
    pub subject: String,
}

impl Certificate {
    /// The SHA-256 of the certificate, as `AB:CD:…`.
    pub fn fingerprint(&self) -> String {
        let digest = ring::digest::digest(&ring::digest::SHA256, &self.der);
        digest
            .as_ref()
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// The certificate as PEM, 64 characters a line.
    pub fn pem(&self) -> String {
        pem_of(&self.der)
    }

    /// What an admin sees of it.
    pub fn summary(&self, now: OffsetDateTime) -> serde_json::Value {
        let format = &time::format_description::well_known::Rfc3339;
        serde_json::json!({
            "subject": self.subject,
            "fingerprint": self.fingerprint(),
            "key": self.key.describe(),
            "not_before": self.not_before.format(format).unwrap_or_default(),
            "not_after": self.not_after.format(format).unwrap_or_default(),
            "expired": self.not_after <= now,
            "not_yet_valid": self.not_before > now,
        })
    }
}

/// `der` as a PEM certificate.
pub fn pem_of(der: &[u8]) -> String {
    let text = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in text.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// The certificates in `text`: PEM blocks, or else one base64 DER
/// certificate (as in metadata), whitespace allowed.
pub fn parse_text(text: &str) -> Result<Vec<Certificate>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut blocks: Vec<&str> = Vec::new();
    if text.contains(BEGIN) {
        let mut rest = text;
        while let Some(start) = rest.find(BEGIN) {
            let after = rest.get(start + BEGIN.len()..).unwrap_or_default();
            let end = after
                .find(END)
                .ok_or("a certificate's END CERTIFICATE line is missing")?;
            blocks.push(after.get(..end).unwrap_or_default());
            rest = after.get(end + END.len()..).unwrap_or_default();
        }
    } else if text.starts_with("-----") {
        return Err("only certificates (BEGIN CERTIFICATE) are accepted, not keys".into());
    } else {
        blocks.push(text);
    }
    if blocks.len() > MAX_CERTIFICATES {
        return Err(format!("At most {MAX_CERTIFICATES} certificates"));
    }
    blocks
        .into_iter()
        .map(|block| {
            let compact: String = block.chars().filter(|c| !c.is_whitespace()).collect();
            let der = base64::engine::general_purpose::STANDARD
                .decode(compact.as_bytes())
                .map_err(|_| "a certificate is not valid base64".to_owned())?;
            parse_der(&der)
        })
        .collect()
}

/// A DER reader: tag, contents.
struct Der<'a> {
    rest: &'a [u8],
}

impl<'a> Der<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    fn peek_tag(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    /// The next element: its tag and contents.
    fn next(&mut self) -> Result<(u8, &'a [u8]), String> {
        const BAD: &str = "the certificate is not valid DER";
        let tag = *self.rest.first().ok_or(BAD)?;
        let first = *self.rest.get(1).ok_or(BAD)?;
        let (length, header) = if first < 0x80 {
            (usize::from(first), 2)
        } else {
            let count = usize::from(first & 0x7f);
            if count == 0 || count > 4 {
                return Err(BAD.into());
            }
            let mut length = 0usize;
            for i in 0..count {
                length = (length << 8) | usize::from(*self.rest.get(2 + i).ok_or(BAD)?);
            }
            (length, 2 + count)
        };
        let end = header.checked_add(length).ok_or(BAD)?;
        let contents = self.rest.get(header..end).ok_or(BAD)?;
        self.rest = self.rest.get(end..).ok_or(BAD)?;
        Ok((tag, contents))
    }

    fn expect(&mut self, tag: u8, what: &str) -> Result<&'a [u8], String> {
        match self.next()? {
            (found, contents) if found == tag => Ok(contents),
            _ => Err(format!("the certificate's {what} cannot be read")),
        }
    }
}

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OID: u8 = 0x06;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;

fn digits(text: &[u8]) -> Option<i32> {
    let mut value = 0i32;
    for byte in text {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i32::from(byte - b'0');
    }
    Some(value)
}

/// A certificate time (`UTCTime` or `GeneralizedTime`, in UTC).
fn time_of(tag: u8, text: &[u8]) -> Result<OffsetDateTime, String> {
    const BAD: &str = "the certificate's validity dates cannot be read";
    let (year, rest) = match (tag, text.len()) {
        (UTC_TIME, 13) => {
            let yy = digits(text.get(..2).ok_or(BAD)?).ok_or(BAD)?;
            (
                if yy < 50 { 2000 + yy } else { 1900 + yy },
                text.get(2..).ok_or(BAD)?,
            )
        }
        (GENERALIZED_TIME, 15) => (
            digits(text.get(..4).ok_or(BAD)?).ok_or(BAD)?,
            text.get(4..).ok_or(BAD)?,
        ),
        _ => return Err(BAD.into()),
    };
    if rest.last() != Some(&b'Z') {
        return Err(BAD.into());
    }
    let field = |at: usize| -> Result<i32, String> {
        digits(rest.get(at..at + 2).ok_or(BAD)?).ok_or_else(|| BAD.to_owned())
    };
    let month =
        time::Month::try_from(u8::try_from(field(0)?).map_err(|_| BAD)?).map_err(|_| BAD)?;
    let small = |v: i32| u8::try_from(v).map_err(|_| BAD.to_owned());
    let date = time::Date::from_calendar_date(year, month, small(field(2)?)?).map_err(|_| BAD)?;
    let at = time::Time::from_hms(small(field(4)?)?, small(field(6)?)?, small(field(8)?)?)
        .map_err(|_| BAD)?;
    Ok(time::PrimitiveDateTime::new(date, at).assume_utc())
}

/// The subject's common name.
fn common_name(name: &[u8]) -> String {
    let mut rdns = Der::new(name);
    while let Ok((SET, set)) = rdns.next() {
        let mut attributes = Der::new(set);
        while let Ok((SEQUENCE, pair)) = attributes.next() {
            let mut pair = Der::new(pair);
            let Ok(oid) = pair.expect(OID, "subject") else {
                continue;
            };
            if oid != OID_COMMON_NAME {
                continue;
            }
            if let Ok((tag, value)) = pair.next() {
                // UTF8String, PrintableString, T61String, IA5String.
                if matches!(tag, 0x0c | 0x13 | 0x14 | 0x16) {
                    return String::from_utf8_lossy(value)
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(200)
                        .collect();
                }
            }
        }
    }
    String::new()
}

/// An unsigned big-endian integer's size in bits.
fn bits_of(integer: &[u8]) -> usize {
    let trimmed: &[u8] = {
        let start = integer
            .iter()
            .position(|b| *b != 0)
            .unwrap_or(integer.len());
        integer.get(start..).unwrap_or_default()
    };
    match trimmed.first() {
        Some(first) => trimmed.len() * 8 - first.leading_zeros() as usize,
        None => 0,
    }
}

/// The public key of a SubjectPublicKeyInfo.
fn public_key(spki: &[u8]) -> Result<PublicKey, String> {
    let mut spki = Der::new(spki);
    let algorithm = spki.expect(SEQUENCE, "key algorithm")?;
    let key_bits = spki.expect(BIT_STRING, "public key")?;
    let (unused, key) = key_bits
        .split_first()
        .ok_or("the certificate's public key is empty")?;
    if *unused != 0 {
        return Err("the certificate's public key cannot be read".into());
    }
    let mut algorithm = Der::new(algorithm);
    let oid = algorithm.expect(OID, "key algorithm")?;
    if oid == OID_RSA {
        let mut rsa = Der::new(key);
        let mut fields = Der::new(rsa.expect(SEQUENCE, "RSA key")?);
        let modulus = fields.expect(INTEGER, "RSA key")?;
        fields.expect(INTEGER, "RSA key")?;
        let bits = bits_of(modulus);
        if bits < 2048 {
            return Err(format!(
                "the certificate's RSA key has {bits} bits; at least 2048 are needed"
            ));
        }
        return Ok(PublicKey::Rsa {
            der: key.to_vec(),
            bits,
        });
    }
    if oid == OID_EC {
        let curve = algorithm.expect(OID, "elliptic curve")?;
        return match (curve, key.len(), key.first()) {
            (c, 65, Some(4)) if c == OID_P256 => Ok(PublicKey::EcP256(key.to_vec())),
            (c, 97, Some(4)) if c == OID_P384 => Ok(PublicKey::EcP384(key.to_vec())),
            _ => Err("the certificate's elliptic curve key is not P-256 or P-384".into()),
        };
    }
    Err("the certificate's key is neither RSA nor ECDSA".into())
}

/// A certificate from its DER.
pub fn parse_der(der: &[u8]) -> Result<Certificate, String> {
    if der.len() > MAX_DER {
        return Err("the certificate is too large".into());
    }
    let mut outer = Der::new(der);
    let mut certificate = Der::new(outer.expect(SEQUENCE, "structure")?);
    if !outer.is_empty() {
        return Err("the certificate has data after its end".into());
    }
    let mut tbs = Der::new(certificate.expect(SEQUENCE, "contents")?);
    // [0] version, when not v1.
    if tbs.peek_tag() == Some(0xa0) {
        tbs.next()?;
    }
    tbs.expect(INTEGER, "serial number")?;
    tbs.expect(SEQUENCE, "signature algorithm")?;
    tbs.expect(SEQUENCE, "issuer")?;
    let mut validity = Der::new(tbs.expect(SEQUENCE, "validity")?);
    let (tag, text) = validity.next()?;
    let not_before = time_of(tag, text)?;
    let (tag, text) = validity.next()?;
    let not_after = time_of(tag, text)?;
    let subject = common_name(tbs.expect(SEQUENCE, "subject")?);
    let key = public_key(tbs.expect(SEQUENCE, "public key")?)?;
    Ok(Certificate {
        der: der.to_vec(),
        key,
        not_before,
        not_after,
        subject,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::saml::testkit;

    #[test]
    fn rsa_and_ecdsa_certificates_give_their_keys_dates_and_names() {
        for (signer, described) in [
            (testkit::Signer::rsa(), "RSA 2048"),
            (testkit::Signer::p256(), "ECDSA P-256"),
            (testkit::Signer::p384(), "ECDSA P-384"),
        ] {
            let certificates = parse_text(&signer.pem).unwrap();
            assert_eq!(certificates.len(), 1);
            let certificate = &certificates[0];
            assert_eq!(certificate.key.describe(), described);
            assert_eq!(certificate.subject, "idp.example.com");
            assert!(certificate.not_before < certificate.not_after);
            assert_eq!(certificate.fingerprint().len(), 95);
            // Bare base64 (as metadata carries it) reads the same.
            let bare: String = signer
                .pem
                .lines()
                .filter(|l| !l.starts_with("-----"))
                .collect();
            assert_eq!(parse_text(&bare).unwrap()[0].der, certificate.der);
            assert_eq!(parse_text(&certificate.pem()).unwrap()[0], *certificate);
        }
    }

    #[test]
    fn several_certificates_are_read_for_a_rotation() {
        let text = format!(
            "{}\n{}",
            testkit::Signer::rsa().pem,
            testkit::Signer::p256().pem
        );
        let certificates = parse_text(&text).unwrap();
        assert_eq!(certificates.len(), 2);
        assert_ne!(certificates[0].fingerprint(), certificates[1].fingerprint());
        assert!(parse_text("").unwrap().is_empty());
    }

    #[test]
    fn broken_or_unsupported_certificates_are_refused() {
        let pem = testkit::Signer::rsa().pem;
        for (text, says) in [
            ("-----BEGIN CERTIFICATE-----\nAAAA", "END CERTIFICATE"),
            (
                "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
                "not keys",
            ),
            ("not base64 !!", "base64"),
            ("MIIB", "DER"),
            (&pem.replace("MII", "MIJ"), "DER"),
        ] {
            let error = parse_text(text).unwrap_err();
            assert!(error.contains(says), "{says}: {error}");
        }
        let many = pem.repeat(MAX_CERTIFICATES + 1);
        assert!(parse_text(&many).unwrap_err().contains("At most"));
    }

    #[test]
    fn small_rsa_keys_are_refused() {
        // A 1024-bit RSA key's SubjectPublicKeyInfo.
        let mut modulus = vec![0x00, 0xc0];
        modulus.extend(std::iter::repeat_n(0x11, 127));
        let mut rsa = vec![0x02, 0x81, 0x81];
        rsa.extend(&modulus);
        rsa.extend([0x02, 0x03, 0x01, 0x00, 0x01]);
        let mut rsa_seq = vec![0x30, 0x81, u8::try_from(rsa.len()).unwrap()];
        rsa_seq.extend(rsa);
        let mut bits = vec![0x03, 0x81, u8::try_from(rsa_seq.len() + 1).unwrap(), 0x00];
        bits.extend(rsa_seq);
        let mut spki = vec![0x30, 0x0d, 0x06, 0x09];
        spki.extend(OID_RSA);
        spki.extend([0x05, 0x00]);
        spki.extend(bits);
        let error = public_key(&spki).unwrap_err();
        assert!(error.contains("1024 bits"), "{error}");
    }

    #[test]
    fn certificate_times_are_utc_and_two_digit_years_follow_rfc_5280() {
        let utc = time_of(UTC_TIME, b"491231235959Z").unwrap();
        assert_eq!(utc.year(), 2049);
        assert_eq!(time_of(UTC_TIME, b"500101000000Z").unwrap().year(), 1950);
        let general = time_of(GENERALIZED_TIME, b"20991231235959Z").unwrap();
        assert_eq!(general.year(), 2099);
        assert!(time_of(UTC_TIME, b"491331235959Z").is_err());
        assert!(time_of(UTC_TIME, b"4912312359590").is_err());
    }
}
