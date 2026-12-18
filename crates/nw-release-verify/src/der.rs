//! A small DER reader: exactly what certificates, keys and RFC 3161
//! timestamps need. Every element keeps its raw bytes, so signatures are
//! checked over the bytes as received, never over a re-encoding.

/// Tags used here (universal class, plus context-specific helpers).
pub(crate) mod tag {
    pub const BOOLEAN: u8 = 0x01;
    pub const INTEGER: u8 = 0x02;
    pub const BIT_STRING: u8 = 0x03;
    pub const OCTET_STRING: u8 = 0x04;
    pub const NULL: u8 = 0x05;
    pub const OID: u8 = 0x06;
    pub const UTF8_STRING: u8 = 0x0c;
    pub const UTC_TIME: u8 = 0x17;
    pub const GENERALIZED_TIME: u8 = 0x18;
    pub const SEQUENCE: u8 = 0x30;
    pub const SET: u8 = 0x31;

    /// A constructed context-specific tag, `[n]`.
    pub const fn context(n: u8) -> u8 {
        0xa0 | n
    }

    /// A primitive context-specific tag, `[n] IMPLICIT` of a primitive type.
    pub const fn context_primitive(n: u8) -> u8 {
        0x80 | n
    }
}

/// Why a DER structure could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DerError(pub &'static str);

impl std::fmt::Display for DerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub(crate) type DerResult<T> = Result<T, DerError>;

/// One element: its tag, its contents and its whole encoding.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tlv<'a> {
    pub tag: u8,
    pub value: &'a [u8],
    pub raw: &'a [u8],
}

impl<'a> Tlv<'a> {
    /// A reader over this element's contents.
    pub fn reader(&self) -> Reader<'a> {
        Reader::new(self.value)
    }

    /// The bytes of a BIT STRING with no unused bits.
    pub fn bit_string(&self) -> DerResult<&'a [u8]> {
        match self.value.split_first() {
            Some((0, bytes)) => Ok(bytes),
            Some(_) => Err(DerError("a bit string has unused bits")),
            None => Err(DerError("an empty bit string")),
        }
    }
}

/// Reads elements one after the other from a byte slice.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    pub fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    pub fn peek_tag(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    /// The next element, whatever its tag.
    pub fn any(&mut self) -> DerResult<Tlv<'a>> {
        let data = self.rest;
        let (&tag, after_tag) = data.split_first().ok_or(DerError("truncated element"))?;
        if tag & 0x1f == 0x1f {
            return Err(DerError("high tag numbers are not supported"));
        }
        let Some((&first, mut after)) = after_tag.split_first() else {
            return Err(DerError("truncated length"));
        };
        let len = if first < 0x80 {
            usize::from(first)
        } else {
            let count = usize::from(first & 0x7f);
            if count == 0 {
                return Err(DerError("indefinite lengths are not DER"));
            }
            if count > 4 {
                return Err(DerError("element too long"));
            }
            let (bytes, rest) = after
                .split_at_checked(count)
                .ok_or(DerError("truncated length"))?;
            if bytes.first() == Some(&0) {
                return Err(DerError("non-minimal length"));
            }
            let len = bytes
                .iter()
                .fold(0usize, |len, &b| (len << 8) | usize::from(b));
            if len < 0x80 {
                return Err(DerError("non-minimal length"));
            }
            after = rest;
            len
        };
        let (value, rest) = after
            .split_at_checked(len)
            .ok_or(DerError("truncated element"))?;
        let header = data.len() - after.len();
        let raw = data
            .get(..header + len)
            .ok_or(DerError("truncated element"))?;
        self.rest = rest;
        Ok(Tlv { tag, value, raw })
    }

    /// The next element, which must have `tag`.
    pub fn read(&mut self, tag: u8) -> DerResult<Tlv<'a>> {
        match self.peek_tag() {
            Some(found) if found == tag => self.any(),
            Some(_) => Err(DerError("unexpected element")),
            None => Err(DerError("missing element")),
        }
    }

    /// The next element if it has `tag`.
    pub fn optional(&mut self, tag: u8) -> DerResult<Option<Tlv<'a>>> {
        if self.peek_tag() == Some(tag) {
            self.any().map(Some)
        } else {
            Ok(None)
        }
    }

    /// Fails when bytes are left over.
    pub fn finish(&self) -> DerResult<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(DerError("trailing data"))
        }
    }
}

/// The one element that makes up `data`, which must have `tag`.
pub(crate) fn single(data: &[u8], tag: u8) -> DerResult<Tlv<'_>> {
    let mut reader = Reader::new(data);
    let tlv = reader.read(tag)?;
    reader.finish()?;
    Ok(tlv)
}

/// Object identifiers, as the contents of their DER encoding.
pub(crate) mod oid {
    // Signature and key algorithms.
    pub const ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
    pub const ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
    pub const ECDSA_WITH_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
    pub const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    pub const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    pub const SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
    pub const ED25519: &[u8] = &[0x2b, 0x65, 0x70];

    // Digests.
    pub const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    pub const SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
    pub const SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];

    // Certificate extensions.
    pub const KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
    pub const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
    pub const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
    pub const EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
    pub const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];

    // Fulcio's extensions, 1.3.6.1.4.1.57264.1.N.
    pub const FULCIO_ISSUER_V1: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x01];
    pub const FULCIO_ISSUER_V2: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x08];
    pub const FULCIO_SOURCE_REPOSITORY_URI: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x0c];
    pub const FULCIO_SOURCE_REPOSITORY_REF: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x0e];

    // CMS and RFC 3161.
    pub const SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
    pub const TST_INFO: &[u8] = &[
        0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x10, 0x01, 0x04,
    ];
    pub const CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
    pub const MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_short_and_long_lengths() {
        let mut long = vec![0x04, 0x81, 0x80];
        long.extend(std::iter::repeat_n(7u8, 0x80));
        let tlv = single(&long, tag::OCTET_STRING).unwrap();
        assert_eq!(tlv.value.len(), 0x80);
        assert_eq!(tlv.raw.len(), long.len());

        let short = [0x30, 0x03, 0x02, 0x01, 0x05];
        let seq = single(&short, tag::SEQUENCE).unwrap();
        let mut inner = seq.reader();
        assert_eq!(inner.read(tag::INTEGER).unwrap().value, &[5]);
        inner.finish().unwrap();
    }

    #[test]
    fn refuses_what_is_not_der() {
        // Indefinite length, a non-minimal long form, truncation, trailing bytes.
        assert!(single(&[0x30, 0x80, 0x00, 0x00], tag::SEQUENCE).is_err());
        assert!(single(&[0x04, 0x81, 0x01, 0x00], tag::OCTET_STRING).is_err());
        assert!(single(&[0x04, 0x82, 0x00, 0x90], tag::OCTET_STRING).is_err());
        assert!(single(&[0x04, 0x05, 0x00], tag::OCTET_STRING).is_err());
        assert!(single(&[0x04, 0x01, 0x00, 0x00], tag::OCTET_STRING).is_err());
        assert!(single(&[0x1f, 0x01, 0x00], 0x1f).is_err());
        assert!(single(&[0x04, 0x85, 1, 1, 1, 1, 1], tag::OCTET_STRING).is_err());
        assert!(single(&[], tag::OCTET_STRING).is_err());
        assert!(single(&[0x02, 0x01, 0x00], tag::OCTET_STRING).is_err());
        assert!(single(&[0x04], tag::OCTET_STRING).is_err());
    }

    #[test]
    fn bit_strings_must_use_every_bit() {
        let full = single(&[0x03, 0x02, 0x00, 0xff], tag::BIT_STRING).unwrap();
        assert_eq!(full.bit_string().unwrap(), &[0xff]);
        let partial = single(&[0x03, 0x02, 0x07, 0x80], tag::BIT_STRING).unwrap();
        assert!(partial.bit_string().is_err());
        let empty = single(&[0x03, 0x00], tag::BIT_STRING).unwrap();
        assert!(empty.bit_string().is_err());
    }

    #[test]
    fn optional_elements() {
        let data = [0x05, 0x00, 0x02, 0x01, 0x01];
        let mut reader = Reader::new(&data);
        assert!(reader.optional(tag::BOOLEAN).unwrap().is_none());
        assert!(reader.optional(tag::NULL).unwrap().is_some());
        assert!(!reader.is_empty());
        assert!(reader.read(tag::OID).is_err());
        reader.read(tag::INTEGER).unwrap();
        assert!(reader.is_empty());
        assert!(reader.read(tag::INTEGER).is_err());
    }
}
