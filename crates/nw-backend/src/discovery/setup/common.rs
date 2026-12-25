//! What the auto-enable adapters (`reolink`, `ezviz`) share: their time
//! limits and the ways a step can end.
//!
//! Errors never carry a password, a verification code, a token or a session
//! key: they are shown to the operator and logged.

use std::time::Duration;

/// How long to wait for a connection, and for each reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub connect: Duration,
    pub reply: Duration,
}

impl Limits {
    pub(crate) const REAL: Limits = Limits {
        connect: Duration::from_secs(3),
        reply: Duration::from_secs(5),
    };
}

/// Why an adapter step did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetupError {
    /// Nothing answered (connection refused or timed out). No password was sent.
    Unreachable(String),
    /// Something answered, but not the camera API expected. No password was sent.
    NotThisBrand(String),
    /// The camera refused the username and password (counted, and recorded as
    /// refused, in the sign-in budget).
    Refused,
    /// The password was sent but the camera gave no clear answer (counted in
    /// the budget, not recorded as refused).
    NoClearAnswer(String),
    /// The sign-in budget is spent: nothing was sent.
    HeldBack,
    /// Reolink: its HTTPS port does not answer and sending the password over
    /// plain HTTP was not allowed. Nothing was sent.
    EncryptionUnavailable,
    /// The camera answered but does not offer this setting.
    Unsupported(String),
    /// The camera did not take the change.
    ChangeFailed(String),
    /// The camera's answer could not be read.
    Invalid(String),
    /// Stopped by the operator, or by the job's own limits.
    Cancelled,
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Unreachable(why) => write!(f, "the camera did not answer: {why}"),
            SetupError::NotThisBrand(why) => write!(f, "not the expected camera: {why}"),
            SetupError::Refused => f.write_str("the camera refused the username and password"),
            SetupError::NoClearAnswer(why) => {
                write!(f, "no clear answer after the password was sent: {why}")
            }
            SetupError::HeldBack => f.write_str(
                "the password was not sent again so the camera does not lock the account",
            ),
            SetupError::EncryptionUnavailable => {
                f.write_str("the camera's HTTPS port did not answer")
            }
            SetupError::Unsupported(why) => write!(f, "the camera does not offer this: {why}"),
            SetupError::ChangeFailed(why) => write!(f, "the camera did not take the change: {why}"),
            SetupError::Invalid(why) => write!(f, "the camera's answer could not be read: {why}"),
            SetupError::Cancelled => f.write_str("stopped"),
        }
    }
}
