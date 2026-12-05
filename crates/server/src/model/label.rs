//! Object labels.
//!
//! Any object may carry a label, a short human-chosen name that scripts can
//! target instead of the ID (`baud wait tests`). Labels are not unique: two
//! blocks may both be called `tests`, and a lookup that matches both is
//! ambiguous (see [`ResolveError`](super::ResolveError)).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A validated label.
///
/// 1 to [`Label::MAX_LEN`] ASCII letters, digits, `-`, `_` and `.`, starting
/// with a letter, digit or `_`. A label can't be all digits, so it never
/// shadows a position, it has no `:`, and it can't be a bare UUID, so it never
/// looks like an ID.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Label(String);

impl Label {
    /// The longest label, in bytes.
    pub const MAX_LEN: usize = 64;

    /// Validates `s` as a label.
    pub fn new(s: impl Into<String>) -> Result<Self, LabelError> {
        let s = s.into();
        let first = s.bytes().next().ok_or(LabelError::Empty)?;
        if s.len() > Self::MAX_LEN {
            return Err(LabelError::TooLong);
        }
        if let Some(c) = s
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        {
            return Err(LabelError::InvalidChar(c));
        }
        if !(first.is_ascii_alphanumeric() || first == b'_') {
            return Err(LabelError::InvalidStart);
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(LabelError::AllDigits);
        }
        // Resolution reads a bare UUID as a full ID before it tries labels.
        if uuid::Uuid::try_parse(&s).is_ok() {
            return Err(LabelError::LooksLikeId);
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl AsRef<str> for Label {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for Label {
    type Err = LabelError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for Label {
    type Error = LabelError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<Label> for String {
    fn from(label: Label) -> Self {
        label.0
    }
}

/// Why a string isn't a valid [`Label`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelError {
    Empty,
    TooLong,
    InvalidChar(char),
    InvalidStart,
    AllDigits,
    LooksLikeId,
}

impl fmt::Display for LabelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("label is empty"),
            Self::TooLong => write!(f, "label is longer than {} bytes", Label::MAX_LEN),
            Self::InvalidChar(c) => {
                write!(f, "label contains {c:?}; use letters, digits, -, _ or .")
            }
            Self::InvalidStart => f.write_str("label must start with a letter, digit or _"),
            Self::AllDigits => f.write_str("label can't be all digits"),
            Self::LooksLikeId => f.write_str("label can't be a UUID"),
        }
    }
}

impl std::error::Error for LabelError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_names() {
        for s in ["tests", "build.v2", "_scratch", "a", "2fa", "my-agent_1"] {
            assert_eq!(Label::new(s).unwrap().as_str(), s);
        }
        assert!(Label::new("x".repeat(Label::MAX_LEN)).is_ok());
    }

    #[test]
    fn rejects_bad_names() {
        assert_eq!(Label::new(""), Err(LabelError::Empty));
        assert_eq!(
            Label::new("x".repeat(Label::MAX_LEN + 1)),
            Err(LabelError::TooLong)
        );
        assert_eq!(Label::new("a b"), Err(LabelError::InvalidChar(' ')));
        assert_eq!(Label::new("block:1"), Err(LabelError::InvalidChar(':')));
        assert_eq!(Label::new("café"), Err(LabelError::InvalidChar('é')));
        assert_eq!(Label::new("-x"), Err(LabelError::InvalidStart));
        assert_eq!(Label::new(".x"), Err(LabelError::InvalidStart));
        assert_eq!(Label::new("42"), Err(LabelError::AllDigits));
        for id in [
            "01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a",
            "01938F6E6B8A7C4E9D3A2F1B0C9E8D7A",
        ] {
            assert_eq!(Label::new(id), Err(LabelError::LooksLikeId));
        }
        // Suffixes are fine: a label match takes precedence over them.
        assert!(Label::new("9d3a-2f1b0c9e8d7a").is_ok());
    }

    #[test]
    fn serde_validates() {
        let l: Label = serde_json::from_str("\"tests\"").unwrap();
        assert_eq!(serde_json::to_string(&l).unwrap(), "\"tests\"");
        assert!(serde_json::from_str::<Label>("\"no spaces\"").is_err());
    }
}
