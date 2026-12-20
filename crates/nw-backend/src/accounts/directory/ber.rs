//! The small part of BER (X.690) that LDAP messages use, read and written
//! without panicking.
//!
//! What a directory server sends is untrusted input: release builds abort on
//! a panic, so a malformed answer must be an error. [`read`] checks every
//! length against what is there and limits nesting to [`MAX_DEPTH`] levels
//! (an attacker's deeply nested answer could otherwise exhaust the stack).

/// Tag classes (the top two bits of the identifier octet).
pub const UNIVERSAL: u8 = 0x00;
pub const APPLICATION: u8 = 0x40;
pub const CONTEXT: u8 = 0x80;

/// Universal tag numbers used by LDAP.
pub const BOOLEAN: u8 = 1;
pub const INTEGER: u8 = 2;
pub const OCTET_STRING: u8 = 4;
pub const ENUMERATED: u8 = 10;
pub const SEQUENCE: u8 = 16;
pub const SET: u8 = 17;

/// Deepest nesting read: LDAP answers need a handful of levels.
pub const MAX_DEPTH: usize = 16;

/// One BER element: its class, whether it is constructed, its tag number and
/// its contents (bytes, or the elements inside).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub class: u8,
    pub number: u32,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Primitive(Vec<u8>),
    Constructed(Vec<Element>),
}

impl Element {
    pub fn is(&self, class: u8, number: u32) -> bool {
        self.class == class && self.number == number
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.value {
            Value::Primitive(bytes) => Some(bytes),
            Value::Constructed(_) => None,
        }
    }

    pub fn children(&self) -> Option<&[Element]> {
        match &self.value {
            Value::Constructed(children) => Some(children),
            Value::Primitive(_) => None,
        }
    }

    /// The contents as text (an LDAP string is UTF-8).
    pub fn text(&self) -> Option<String> {
        self.bytes()
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_owned)
    }

    /// An INTEGER or ENUMERATED that fits an i64.
    pub fn integer(&self) -> Option<i64> {
        let bytes = self.bytes()?;
        if bytes.is_empty() || bytes.len() > 8 {
            return None;
        }
        let negative = bytes.first().is_some_and(|b| b & 0x80 != 0);
        let mut value: i64 = if negative { -1 } else { 0 };
        for byte in bytes {
            value = (value << 8) | i64::from(*byte);
        }
        Some(value)
    }
}

/// Why bytes are not a BER element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// More bytes are needed.
    Incomplete,
    /// Not valid BER, nested too deeply, or too long.
    Invalid,
}

/// The length of the element at the start of `input` (identifier, length and
/// contents), when all its header is there. A message longer than `max` is
/// refused.
pub fn frame_len(input: &[u8], max: usize) -> Result<usize, Error> {
    let (header, content) = header(input)?;
    let total = header.checked_add(content).ok_or(Error::Invalid)?;
    if total > max {
        return Err(Error::Invalid);
    }
    Ok(total)
}

/// (identifier and length octets, contents length) of the element at the
/// start of `input`.
fn header(input: &[u8]) -> Result<(usize, usize), Error> {
    let first = *input.first().ok_or(Error::Incomplete)?;
    // High tag numbers (31 and above) never occur in LDAP.
    if first & 0x1f == 0x1f {
        return Err(Error::Invalid);
    }
    let length = *input.get(1).ok_or(Error::Incomplete)?;
    if length < 0x80 {
        return Ok((2, usize::from(length)));
    }
    let octets = usize::from(length & 0x7f);
    // 0x80 is the indefinite form, which LDAP does not allow; more than four
    // length octets would be gigabytes.
    if octets == 0 || octets > 4 {
        return Err(Error::Invalid);
    }
    let mut content: usize = 0;
    for index in 0..octets {
        let byte = *input.get(2 + index).ok_or(Error::Incomplete)?;
        content = (content << 8) | usize::from(byte);
    }
    Ok((2 + octets, content))
}

/// The element at the start of `input` and the bytes after it.
pub fn read(input: &[u8]) -> Result<(Element, &[u8]), Error> {
    read_at(input, 0)
}

fn read_at(input: &[u8], depth: usize) -> Result<(Element, &[u8]), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Invalid);
    }
    let first = *input.first().ok_or(Error::Incomplete)?;
    let (header_len, content_len) = header(input)?;
    let end = header_len.checked_add(content_len).ok_or(Error::Invalid)?;
    let content = input.get(header_len..end).ok_or(Error::Incomplete)?;
    let rest = input.get(end..).ok_or(Error::Incomplete)?;
    let class = first & 0xc0;
    let number = u32::from(first & 0x1f);
    let value = if first & 0x20 != 0 {
        let mut children = Vec::new();
        let mut inner = content;
        while !inner.is_empty() {
            // Inside a complete element, a short child is malformed.
            let (child, after) = read_at(inner, depth + 1).map_err(|_| Error::Invalid)?;
            children.push(child);
            inner = after;
        }
        Value::Constructed(children)
    } else {
        Value::Primitive(content.to_vec())
    };
    Ok((
        Element {
            class,
            number,
            value,
        },
        rest,
    ))
}

/// Writes elements. Tag numbers are below 31 (one identifier octet).
pub fn tlv(class: u8, constructed: bool, number: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(class | if constructed { 0x20 } else { 0 } | (number & 0x1f));
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = (len as u64).to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        let significant = bytes.get(skip..).unwrap_or(&[]);
        out.push(0x80 | significant.len() as u8);
        out.extend_from_slice(significant);
    }
    out.extend_from_slice(content);
    out
}

pub fn octets(content: &[u8]) -> Vec<u8> {
    tlv(UNIVERSAL, false, OCTET_STRING, content)
}

pub fn integer_bytes(class: u8, number: u8, value: i64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    // The shortest two's-complement form.
    let mut start = 0;
    while start < 7 {
        let (Some(this), Some(next)) = (bytes.get(start), bytes.get(start + 1)) else {
            break;
        };
        let redundant = (*this == 0x00 && next & 0x80 == 0) || (*this == 0xff && next & 0x80 != 0);
        if !redundant {
            break;
        }
        start += 1;
    }
    tlv(class, false, number, bytes.get(start..).unwrap_or(&[]))
}

pub fn integer(value: i64) -> Vec<u8> {
    integer_bytes(UNIVERSAL, INTEGER, value)
}

pub fn enumerated(value: i64) -> Vec<u8> {
    integer_bytes(UNIVERSAL, ENUMERATED, value)
}

pub fn boolean(value: bool) -> Vec<u8> {
    tlv(
        UNIVERSAL,
        false,
        BOOLEAN,
        &[if value { 0xff } else { 0x00 }],
    )
}

pub fn sequence(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(UNIVERSAL, true, SEQUENCE, &parts.concat())
}

/// `tag` (as `ldap3`'s filter parser makes it) in BER.
pub fn from_structure(tag: &ldap3::asn1::StructureTag) -> Option<Vec<u8>> {
    use ldap3::asn1::{TagClass, PL};
    let class = match tag.class {
        TagClass::Universal => UNIVERSAL,
        TagClass::Application => APPLICATION,
        TagClass::Context => CONTEXT,
        TagClass::Private => 0xc0,
    };
    let number = u8::try_from(tag.id).ok().filter(|n| *n < 31)?;
    Some(match &tag.payload {
        PL::P(bytes) => tlv(class, false, number, bytes),
        PL::C(children) => {
            let mut content = Vec::new();
            for child in children {
                content.extend(from_structure(child)?);
            }
            tlv(class, true, number, &content)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements_round_trip() {
        let message = sequence(&[
            integer(7),
            tlv(
                APPLICATION,
                true,
                0,
                &[integer(3), octets(b"cn=x"), tlv(CONTEXT, false, 0, b"pw")].concat(),
            ),
        ]);
        let (element, rest) = read(&message).unwrap();
        assert!(rest.is_empty());
        assert!(element.is(UNIVERSAL, u32::from(SEQUENCE)));
        let children = element.children().unwrap();
        assert_eq!(children[0].integer(), Some(7));
        let bind = children[1].children().unwrap();
        assert_eq!(bind[1].text().as_deref(), Some("cn=x"));
        assert!(bind[2].is(CONTEXT, 0));
    }

    #[test]
    fn integers_use_the_shortest_form() {
        for (value, encoded) in [
            (0_i64, vec![2, 1, 0]),
            (127, vec![2, 1, 127]),
            (128, vec![2, 2, 0, 128]),
            (256, vec![2, 2, 1, 0]),
            (-1, vec![2, 1, 0xff]),
            (-129, vec![2, 2, 0xff, 0x7f]),
        ] {
            assert_eq!(integer(value), encoded, "{value}");
            assert_eq!(read(&encoded).unwrap().0.integer(), Some(value));
        }
    }

    #[test]
    fn long_lengths_are_written_and_read() {
        let content = vec![b'a'; 300];
        let encoded = octets(&content);
        assert_eq!(&encoded[..4], &[4, 0x82, 0x01, 0x2c]);
        assert_eq!(frame_len(&encoded, 1024), Ok(304));
        assert_eq!(read(&encoded).unwrap().0.bytes().unwrap().len(), 300);
    }

    #[test]
    fn malformed_input_is_an_error_never_a_panic() {
        // Short, truncated, indefinite, too long, high tag numbers.
        for bytes in [
            vec![],
            vec![0x30],
            vec![0x30, 0x05, 0x02, 0x01],
            vec![0x30, 0x80, 0x00, 0x00],
            vec![0x30, 0x85, 1, 2, 3, 4, 5],
            vec![0x1f, 0x01, 0x00],
            vec![0x30, 0x03, 0x02, 0x05, 0x00],
        ] {
            assert!(read(&bytes).is_err(), "{bytes:?}");
        }
        assert_eq!(
            frame_len(&[0x30, 0x84, 0x7f, 0xff, 0xff, 0xff], 1 << 20),
            Err(Error::Invalid)
        );
        // Nesting past the limit.
        let mut nested = octets(b"x");
        for _ in 0..(MAX_DEPTH + 2) {
            nested = sequence(&[nested]);
        }
        assert_eq!(read(&nested).unwrap_err(), Error::Invalid);
        // Every prefix of a valid message, and every single-byte change of it.
        let message = sequence(&[
            integer(1),
            tlv(
                APPLICATION,
                true,
                1,
                &[enumerated(0), octets(b""), octets(b"")].concat(),
            ),
        ]);
        for cut in 0..message.len() {
            let _ = read(&message[..cut]);
        }
        for index in 0..message.len() {
            for byte in [0x00, 0x30, 0x7f, 0x80, 0x84, 0xff] {
                let mut changed = message.clone();
                changed[index] = byte;
                let _ = read(&changed);
            }
        }
        assert_eq!(
            Element {
                class: 0,
                number: 2,
                value: Value::Primitive(vec![1; 9])
            }
            .integer(),
            None
        );
    }

    #[test]
    fn ldap3_filters_become_ber() {
        let tag = ldap3::parse_filter("(&(objectClass=user)(sAMAccountName=ann))").unwrap();
        let bytes = from_structure(&ldap3::asn1::ASNTag::into_structure(tag)).unwrap();
        let (filter, rest) = read(&bytes).unwrap();
        assert!(rest.is_empty());
        assert!(filter.is(CONTEXT, 0), "an and-filter");
        assert_eq!(filter.children().unwrap().len(), 2);
    }
}
