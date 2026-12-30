//! Why a command failed, and the exit status each failure gives.
//!
//! The exit codes are the CLI's contract with scripts (see the crate
//! README and `baud --help`):
//!
//! | Code | Meaning |
//! |---|---|
//! | 0 | success |
//! | 1 | failed: the server couldn't do it, or the connection broke |
//! | 2 | bad usage: arguments, params or a method the server doesn't have |
//! | 3 | target not found or ambiguous |
//! | 4 | server unreachable |
//! | 130 | interrupted (SIGINT) |

use std::fmt;

use baud_proto::{ErrorCode, ErrorObject};
use serde_json::{Map, Value, json};

pub const EXIT_FAILED: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_TARGET: u8 = 3;
pub const EXIT_UNREACHABLE: u8 = 4;
pub const EXIT_INTERRUPTED: u8 = 130;

#[derive(Debug)]
pub enum Failure {
    /// The command line was wrong (exit 2).
    Usage(String),
    /// This machine has paired with no server of this name (exit 3).
    NoHost(String),
    /// No server could be reached, or the one there can't be trusted
    /// (exit 4).
    Unreachable(String),
    /// The server answered with an error (exit code by error code).
    Rpc(ErrorObject),
    /// Anything else: the connection broke after the handshake, or the
    /// server's answer made no sense (exit 1).
    Failed(String),
    /// SIGINT stopped it (exit 130), where the command catches it rather
    /// than dying of it (`baud attach`, whose terminal must be put back).
    Interrupted,
}

impl Failure {
    pub fn exit_code(&self) -> u8 {
        match self {
            Failure::Usage(_) => EXIT_USAGE,
            Failure::NoHost(_) => EXIT_TARGET,
            Failure::Unreachable(_) => EXIT_UNREACHABLE,
            Failure::Failed(_) => EXIT_FAILED,
            Failure::Interrupted => EXIT_INTERRUPTED,
            Failure::Rpc(e) => match e.code {
                ErrorCode::NotFound | ErrorCode::Ambiguous => EXIT_TARGET,
                // The call itself was wrong: bad params (a label that breaks
                // the rules, say) or a method this server doesn't offer.
                ErrorCode::InvalidParams | ErrorCode::MethodNotFound => EXIT_USAGE,
                _ => EXIT_FAILED,
            },
        }
    }

    /// The stable name `--json` reports: the protocol's error name for a
    /// server error, else `usage`, `not_found`, `unreachable` or `failed`.
    pub fn name(&self) -> &'static str {
        match self {
            Failure::Usage(_) => "usage",
            Failure::NoHost(_) => ErrorCode::NotFound.name(),
            Failure::Unreachable(_) => "unreachable",
            Failure::Failed(_) => "failed",
            Failure::Interrupted => "interrupted",
            Failure::Rpc(e) => e.code.name(),
        }
    }

    /// The error as `--json` prints it, on stderr:
    /// `{"error": {"name", "message", "code"?, "data"?}}`. `code` and
    /// `data` are the server's, and only there for a server error.
    pub fn to_json(&self) -> Value {
        let mut error = Map::new();
        error.insert("name".into(), self.name().into());
        error.insert("message".into(), self.message().into());
        if let Failure::Rpc(e) = self {
            error.insert("code".into(), e.code.code().into());
            if let Some(data) = &e.data {
                error.insert("data".into(), data.clone());
            }
        }
        json!({ "error": error })
    }

    fn message(&self) -> &str {
        match self {
            Failure::Usage(m)
            | Failure::NoHost(m)
            | Failure::Unreachable(m)
            | Failure::Failed(m) => m,
            Failure::Interrupted => "interrupted",
            Failure::Rpc(e) => &e.message,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Rpc(e) => write!(f, "{} ({})", e.message, e.code.name()),
            other => f.write_str(other.message()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(code: ErrorCode) -> Failure {
        Failure::Rpc(ErrorObject::from_code(code))
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Failure::Usage("x".into()).exit_code(), 2);
        assert_eq!(Failure::Unreachable("x".into()).exit_code(), 4);
        assert_eq!(Failure::Failed("x".into()).exit_code(), 1);
        assert_eq!(Failure::Interrupted.exit_code(), 130);
        assert_eq!(rpc(ErrorCode::NotFound).exit_code(), 3);
        assert_eq!(rpc(ErrorCode::Ambiguous).exit_code(), 3);
        assert_eq!(rpc(ErrorCode::InvalidParams).exit_code(), 2);
        assert_eq!(rpc(ErrorCode::MethodNotFound).exit_code(), 2);
        for code in [
            ErrorCode::InternalError,
            ErrorCode::NoSpace,
            ErrorCode::PermissionDenied,
            ErrorCode::UnsupportedVersion,
            ErrorCode::Other(-31999),
        ] {
            assert_eq!(rpc(code).exit_code(), 1, "{code:?}");
        }
    }

    #[test]
    fn json_shape() {
        let e = ErrorObject::new(ErrorCode::NotFound, "no session \"x\"").with_data(json!(1));
        assert_eq!(
            Failure::Rpc(e).to_json(),
            json!({"error": {"name": "not_found", "message": "no session \"x\"",
                             "code": -32003, "data": 1}})
        );
        assert_eq!(
            Failure::Unreachable("gone".into()).to_json(),
            json!({"error": {"name": "unreachable", "message": "gone"}})
        );
    }
}
