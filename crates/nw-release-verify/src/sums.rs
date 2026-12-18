//! The verified checksum list: `sha256sum` output, read strictly.

use crate::{time, VerifyError};

/// The largest `SHA256SUMS` accepted (64 KiB).
pub const SUMS_LIMIT: usize = 64 * 1024;

/// The longest file name accepted in the list.
const NAME_LIMIT: usize = 255;

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    digest: [u8; 32],
}

/// A `SHA256SUMS` file whose signature has been verified.
///
/// Only [`crate::verify_sums`] makes one, so holding a `SignedSums` means the
/// list was signed by the release identity that was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedSums {
    entries: Vec<Entry>,
    signed_at: i64,
}

fn format_error(line: usize, why: &str) -> VerifyError {
    VerifyError::SumsFormat(format!("line {line}: {why}"))
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// 64 lowercase hexadecimal digits.
fn parse_digest(text: &str) -> Option<[u8; 32]> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if pairs.len() != 32 || !rest.is_empty() {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, &[high, low]) in out.iter_mut().zip(pairs) {
        *slot = (hex_digit(high)? << 4) | hex_digit(low)?;
    }
    Some(out)
}

/// A plain file name: no directories, no control characters, no padding.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_LIMIT
        && name != "."
        && name != ".."
        && name.trim() == name
        && !name
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
}

impl SignedSums {
    /// Reads the list: `<64 lowercase hex>  <name>` per line, every line
    /// ending in a newline, no duplicates, at least one entry.
    pub(crate) fn parse(sums: &[u8], signed_at: i64) -> Result<Self, VerifyError> {
        if sums.len() > SUMS_LIMIT {
            return Err(VerifyError::SumsTooLarge);
        }
        let text = std::str::from_utf8(sums)
            .map_err(|_| VerifyError::SumsFormat("not UTF-8 text".into()))?;
        let Some(body) = text.strip_suffix('\n') else {
            return Err(VerifyError::SumsFormat(
                "empty, or the last line has no newline".into(),
            ));
        };
        let mut entries: Vec<Entry> = Vec::new();
        for (index, line) in body.split('\n').enumerate() {
            let number = index + 1;
            let (digest, name) = match (line.get(..64), line.get(64..66), line.get(66..)) {
                (Some(digest), Some("  "), Some(name)) => (digest, name),
                _ => return Err(format_error(number, "not \"<sha256>  <name>\"")),
            };
            let digest = parse_digest(digest)
                .ok_or_else(|| format_error(number, "not 64 lowercase hexadecimal digits"))?;
            if !valid_name(name) {
                return Err(format_error(number, "not a plain file name"));
            }
            if entries.iter().any(|entry| entry.name == name) {
                return Err(format_error(number, "the name is listed twice"));
            }
            entries.push(Entry {
                name: name.to_owned(),
                digest,
            });
        }
        Ok(Self { entries, signed_at })
    }

    /// The SHA-256 listed for `asset`, if it is listed.
    pub fn digest(&self, asset: &str) -> Option<&[u8; 32]> {
        self.entries
            .iter()
            .find(|entry| entry.name == asset)
            .map(|entry| &entry.digest)
    }

    /// Every listed name with its SHA-256, in file order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &[u8; 32])> {
        self.entries
            .iter()
            .map(|entry| (entry.name.as_str(), &entry.digest))
    }

    /// When the list was signed (Unix seconds): the earliest verified time,
    /// from the transparency log or a timestamp authority.
    pub fn signed_at(&self) -> i64 {
        self.signed_at
    }

    /// [`Self::signed_at`] as `YYYY-MM-DDTHH:MM:SSZ`.
    pub fn signed_at_utc(&self) -> String {
        time::format_utc(self.signed_at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn parse(text: &str) -> Result<SignedSums, VerifyError> {
        SignedSums::parse(text.as_bytes(), 0)
    }

    #[test]
    fn reads_sha256sum_output() {
        let text = format!("{A}  plugin-linux.tar.gz\n{B}  plugin windows.zip\n");
        let sums = parse(&text).unwrap();
        assert_eq!(
            sums.digest("plugin-linux.tar.gz").unwrap()[..2],
            [0x01, 0x23]
        );
        assert_eq!(sums.digest("plugin windows.zip").unwrap()[31], 0x10);
        assert!(sums.digest("missing").is_none());
        let names: Vec<_> = sums.entries().map(|(name, _)| name).collect();
        assert_eq!(names, ["plugin-linux.tar.gz", "plugin windows.zip"]);
        assert_eq!(sums.signed_at_utc(), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn refuses_malformed_lines() {
        let upper = A.to_uppercase();
        for text in [
            String::new(),
            "\n".to_string(),
            format!("{A}  a"),
            format!("{A}  a\n\n"),
            format!("{A}  a\r\n"),
            format!("{A} *a\n"),
            format!("{A} a\n"),
            format!("{A}\ta\n"),
            format!("{upper}  a\n"),
            format!("{}  a\n", &A[..63]),
            format!("{A}0  a\n"),
            format!("{}g  a\n", &A[..63]),
            format!("{A}  \n"),
            format!("{A}   a\n"),
            format!("{A}  a \n"),
            format!("{A}  dir/a\n"),
            format!("{A}  dir\\a\n"),
            format!("{A}  ..\n"),
            format!("{A}  .\n"),
            format!("{A}  a\u{7}\n"),
            format!("{A}  {}\n", "n".repeat(256)),
            format!("é{}  a\n", &A[..62]),
            format!("# comment\n{A}  a\n"),
        ] {
            assert!(
                matches!(parse(&text), Err(VerifyError::SumsFormat(_))),
                "{text:?}"
            );
        }
        assert!(SignedSums::parse(&[0xff, b'\n'], 0).is_err());
    }

    #[test]
    fn refuses_duplicate_names() {
        let text = format!("{A}  a\n{B}  b\n{B}  a\n");
        let error = parse(&text).unwrap_err();
        assert!(error.to_string().contains("line 3"), "{error}");
    }

    #[test]
    fn refuses_oversized_lists() {
        let line = format!("{A}  a\n");
        let big = line.repeat(SUMS_LIMIT / line.len() + 1);
        assert!(matches!(parse(&big), Err(VerifyError::SumsTooLarge)));
    }
}
