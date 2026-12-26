//! Whether a saved camera password is a well-known default or weak one.
//!
//! Only the password the user saved is compared, here in memory: nothing is
//! sent to the camera, so a check can never lock an account. What leaves this
//! module is a [`PasswordVerdict`], never the password or the list entry it
//! matched (that entry would be the password).

/// Passwords cameras ship with or that are tried first by anyone scanning
/// for cameras, compared without regard to case.
const KNOWN_DEFAULTS: &[&str] = &[
    "admin",
    "administrator",
    "admin1",
    "admin12",
    "admin123",
    "admin1234",
    "admin12345",
    "password",
    "password1",
    "password123",
    "pass",
    "pass123",
    "passw0rd",
    "root",
    "toor",
    "user",
    "guest",
    "default",
    "system",
    "service",
    "support",
    "supervisor",
    "camera",
    "ipcam",
    "webcam",
    "security",
    "changeme",
    "letmein",
    "qwerty",
    "abc123",
    "123",
    "12345",
    "123456",
    "1234567",
    "12345678",
    "123456789",
    "1234567890",
    "54321",
    "4321",
    "111111",
    "1111",
    "0000",
    "000000",
    "888888",
    "666666",
    "9999",
    "ubnt",
    "hikvision",
    "dahua",
    "meinsm",
    "vizxv",
    "xc3511",
    "jvbzd",
    "anko",
    "klv123",
    "klv1234",
    "hi3518",
    "7ujmko0admin",
    "tljwpbo6",
    "ikwb",
    "realtek",
    "1234qwer",
];

/// Fewer characters than this can be found by trying them all.
const SHORT: usize = 8;

/// What a saved password is, worst last (the order [`PasswordVerdict::rank`]
/// gives).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PasswordVerdict {
    /// Nothing saved for this camera.
    NoCredentials,
    /// Not a password this check knows to be weak.
    NotListed,
    /// On no list, but shorter than [`SHORT`] characters: quickly guessed.
    Short,
    /// A well-known default, one character repeated, or a run of digits.
    KnownDefault,
    /// The same as the username.
    SameAsUsername,
    /// A username with an empty password.
    Empty,
}

impl PasswordVerdict {
    pub(crate) fn rank(self) -> u8 {
        match self {
            Self::NoCredentials => 0,
            Self::NotListed => 1,
            Self::Short => 2,
            Self::KnownDefault => 3,
            Self::SameAsUsername => 4,
            Self::Empty => 5,
        }
    }

    /// The worse of two verdicts.
    pub(crate) fn worst(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// The verdict for one saved username and password pair. Both are only read.
pub(crate) fn password_verdict(username: &str, password: &str) -> PasswordVerdict {
    if username.is_empty() && password.is_empty() {
        return PasswordVerdict::NoCredentials;
    }
    if password.is_empty() {
        return PasswordVerdict::Empty;
    }
    if !username.is_empty() && username.trim().eq_ignore_ascii_case(password.trim()) {
        return PasswordVerdict::SameAsUsername;
    }
    let trimmed = password.trim();
    if KNOWN_DEFAULTS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(trimmed))
        || repeated(trimmed)
        || digit_run(trimmed)
    {
        return PasswordVerdict::KnownDefault;
    }
    if trimmed.chars().count() < SHORT {
        return PasswordVerdict::Short;
    }
    PasswordVerdict::NotListed
}

/// One character repeated (`aaaa`, `7777`), any length from 1.
fn repeated(password: &str) -> bool {
    let mut chars = password.chars();
    chars
        .next()
        .is_some_and(|first| chars.all(|other| other == first))
}

/// Four or more digits counting up or down by one (`2345`, `98765`).
fn digit_run(password: &str) -> bool {
    let digits: Vec<u32> = password.chars().filter_map(|c| c.to_digit(10)).collect();
    if digits.len() < 4 || digits.len() != password.chars().count() {
        return false;
    }
    let steps = |up: bool| {
        digits.windows(2).all(|pair| match pair {
            [a, b] if up => (a + 1) % 10 == *b,
            [a, b] => (b + 1) % 10 == *a,
            _ => false,
        })
    };
    steps(true) || steps(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_default_is_found_whatever_its_case() {
        for known in KNOWN_DEFAULTS {
            assert_eq!(
                password_verdict("someone", known),
                PasswordVerdict::KnownDefault,
                "{known}"
            );
            assert_eq!(
                password_verdict("someone", &known.to_uppercase()),
                PasswordVerdict::KnownDefault,
                "{known}"
            );
        }
        assert_eq!(
            password_verdict("someone", " admin "),
            PasswordVerdict::KnownDefault
        );
    }

    #[test]
    fn weak_shapes_are_found() {
        assert_eq!(
            password_verdict("cam", "aaaaaaa"),
            PasswordVerdict::KnownDefault
        );
        assert_eq!(
            password_verdict("cam", "2345"),
            PasswordVerdict::KnownDefault
        );
        assert_eq!(
            password_verdict("cam", "98765"),
            PasswordVerdict::KnownDefault
        );
        assert_eq!(
            password_verdict("cam", "7890123"),
            PasswordVerdict::KnownDefault,
            "runs wrap past 9"
        );
        assert_eq!(password_verdict("cam", "2468"), PasswordVerdict::Short);
        assert_eq!(password_verdict("cam", "a2345"), PasswordVerdict::Short);
        assert_eq!(
            password_verdict("cam", "a2345-b6789"),
            PasswordVerdict::NotListed
        );
    }

    #[test]
    fn the_username_and_an_empty_password_are_weak() {
        assert_eq!(
            password_verdict("Operator", "operator"),
            PasswordVerdict::SameAsUsername
        );
        assert_eq!(password_verdict("admin", ""), PasswordVerdict::Empty);
        assert_eq!(password_verdict("", ""), PasswordVerdict::NoCredentials);
        assert_eq!(
            password_verdict("", "admin"),
            PasswordVerdict::KnownDefault,
            "a password alone is still compared"
        );
    }

    #[test]
    fn a_strong_password_passes() {
        assert_eq!(
            password_verdict("admin", "Tq7!rain-Lamp-42"),
            PasswordVerdict::NotListed
        );
    }

    #[test]
    fn the_worst_verdict_wins() {
        use PasswordVerdict::*;
        assert_eq!(NotListed.worst(KnownDefault), KnownDefault);
        assert_eq!(Empty.worst(SameAsUsername), Empty);
        assert_eq!(NoCredentials.worst(NotListed), NotListed);
        assert_eq!(KnownDefault.worst(NoCredentials), KnownDefault);
    }
}
