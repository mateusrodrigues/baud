//! Access scopes, as written in authorized_devices.
//!
//! From the server security model (Scopes):
//!
//! | Scope          | Read output       | Send input     | Start or kill sessions | Server API and config |
//! |----------------|-------------------|----------------|------------------------|-----------------------|
//! | `full`         | Yes               | Yes            | Yes                    | Yes                   |
//! | `input`        | Yes               | Yes            | No                     | No                    |
//! | `read-only`    | Yes               | No             | No                     | No                    |
//! | `session:<id>` | Only that session | Per base scope | No                     | No                    |
//!
//! A per-session grant always names its base scope:
//! `session:<uuid>:read-only` or `session:<uuid>:input`. A bare
//! `session:<uuid>` is not a scope, so a line never gets a base scope it
//! didn't spell out. Which methods each scope allows is the scope checker's
//! job (`baud-server`'s `network::scopes`, tabled in `spec/scopes.md`);
//! this module only names the scopes and parses their text.

use std::fmt;
use std::str::FromStr;

/// What a device may do on the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Everything, including pairing, revoking and changing scopes.
    Full,
    /// Read output and send input; no session lifecycle or server API.
    Input,
    /// Read output (capture and events) only.
    ReadOnly,
    /// One session only, with `base` as the scope within it.
    Session {
        /// The session the grant is for.
        id: SessionUuid,
        /// What the device may do in that session.
        base: SessionBase,
    },
}

/// The base scope of a per-session grant: what the device may do within
/// its one session. Session lifecycle and the server API are never
/// included, so `full` is not a base scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionBase {
    /// Read the session's output only (`session:<uuid>:read-only`).
    ReadOnly,
    /// Read the session's output and send it input (`session:<uuid>:input`).
    Input,
}

impl SessionBase {
    /// The base scope as the matching device-wide scope, for the scope
    /// checker to apply within the session.
    pub fn as_scope(self) -> Scope {
        match self {
            Self::ReadOnly => Scope::ReadOnly,
            Self::Input => Scope::Input,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Input => "input",
        }
    }
}

/// The UUID of a session ID (the `<uuid>` of `session:<uuid>`), as 16
/// bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionUuid(pub [u8; 16]);

impl fmt::Display for SessionUuid {
    /// The lowercase hyphenated form, `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for SessionUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for SessionUuid {
    type Err = ();

    /// Parses the hyphenated form only (8-4-4-4-12 hex digits, either case),
    /// the form session IDs use.
    fn from_str(s: &str) -> Result<Self, ()> {
        let b = s.as_bytes();
        if b.len() != 36 {
            return Err(());
        }
        let mut out = [0u8; 16];
        let mut nibbles = 0usize;
        for (i, &c) in b.iter().enumerate() {
            if matches!(i, 8 | 13 | 18 | 23) {
                if c != b'-' {
                    return Err(());
                }
                continue;
            }
            let v = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(()),
            };
            out[nibbles / 2] |= if nibbles.is_multiple_of(2) { v << 4 } else { v };
            nibbles += 1;
        }
        Ok(Self(out))
    }
}

/// The scopes, as error messages list them.
pub(crate) const EXPECTED: &str =
    "expected full, input, read-only, session:<uuid>:read-only or session:<uuid>:input";

/// Text that isn't one of the scopes above.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseScopeError;

impl fmt::Display for ParseScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(EXPECTED)
    }
}

impl std::error::Error for ParseScopeError {}

impl FromStr for Scope {
    type Err = ParseScopeError;

    /// Parses a scope's exact text. Matching is case-sensitive and nothing
    /// else is accepted, so a typo never becomes some other scope.
    fn from_str(s: &str) -> Result<Self, ParseScopeError> {
        match s {
            "full" => Ok(Self::Full),
            "input" => Ok(Self::Input),
            "read-only" => Ok(Self::ReadOnly),
            _ => parse_session(s).ok_or(ParseScopeError),
        }
    }
}

/// `session:<uuid>:read-only` or `session:<uuid>:input`, exactly.
fn parse_session(s: &str) -> Option<Scope> {
    let rest = s.strip_prefix("session:")?;
    // `get` is `None` if 36 isn't a char boundary, as for non-ASCII text.
    let id = rest.get(..36)?.parse().ok()?;
    let base = match &rest[36..] {
        ":read-only" => SessionBase::ReadOnly,
        ":input" => SessionBase::Input,
        _ => return None,
    };
    Some(Scope::Session { id, base })
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("full"),
            Self::Input => f.write_str("input"),
            Self::ReadOnly => f.write_str("read-only"),
            Self::Session { id, base } => write!(f, "session:{id}:{}", base.as_str()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for s in [
            "full",
            "input",
            "read-only",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:read-only",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input",
        ] {
            assert_eq!(s.parse::<Scope>().unwrap().to_string(), s);
        }
    }

    #[test]
    fn session_scopes_name_their_base() {
        let id: SessionUuid = "01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a".parse().unwrap();
        assert_eq!(
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:read-only".parse(),
            Ok(Scope::Session {
                id,
                base: SessionBase::ReadOnly
            })
        );
        assert_eq!(
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input".parse(),
            Ok(Scope::Session {
                id,
                base: SessionBase::Input
            })
        );
        assert_eq!(SessionBase::ReadOnly.as_scope(), Scope::ReadOnly);
        assert_eq!(SessionBase::Input.as_scope(), Scope::Input);
    }

    #[test]
    fn session_uuid_normalizes_case() {
        let s: Scope = "session:01938F6E-6B8A-7C4E-9D3A-2F1B0C9E8D7A:input"
            .parse()
            .unwrap();
        assert_eq!(
            s.to_string(),
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input"
        );
    }

    #[test]
    fn rejects_everything_else() {
        for s in [
            "",
            "Full",
            "FULL",
            "full ",
            " full",
            "admin",
            "all",
            "read",
            "readonly",
            "read_only",
            "input-only",
            "rw",
            "session",
            "session:",
            "session:nope",
            "session:session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a",
            "session:01938f6e6b8a7c4e9d3a2f1b0c9e8d7a",
            "session:{01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a}",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7g",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7aa",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7aa:input",
            "full,input",
            // A per-session grant must name its base scope, exactly.
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:full",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input-only",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:readonly",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:Input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:READ-ONLY",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input:input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input:",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:read-only:input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a::input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input ",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a-input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a/input",
            "session:input:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a",
            "Session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8d7a:input",
            "session:01938f6e-6b8a-7c4e-9d3a-2f1b0c9e8déa:input",
        ] {
            assert_eq!(s.parse::<Scope>(), Err(ParseScopeError), "{s:?}");
        }
    }
}
