//! Control plane error codes.
//!
//! The first five are JSON-RPC 2.0's own. Baud's codes sit in the range
//! JSON-RPC reserves for server errors (-32000 to -32099). The table in
//! `spec/control-plane.md` lists the same codes; a test keeps the two in step.
//!
//! The Baud codes are provisional until the methods that return them land.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An error code. Codes this version doesn't know parse as [`ErrorCode::Other`]
/// so that a newer peer's errors still come through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// -32700: the message isn't valid JSON.
    ParseError,
    /// -32600: valid JSON, but not a valid request.
    InvalidRequest,
    /// -32601: no such method, or not available on this connection.
    MethodNotFound,
    /// -32602: the params don't match the method's schema.
    InvalidParams,
    /// -32603: the server failed while handling a valid request.
    InternalError,
    /// -32000: a call other than the handshake came before the handshake.
    HandshakeRequired,
    /// -32001: the peers share no protocol version.
    UnsupportedVersion,
    /// -32002: the connection's access scope doesn't allow this call.
    PermissionDenied,
    /// -32003: the target (session, window, block or client) doesn't exist.
    NotFound,
    /// -32004: the target matches more than one object.
    Ambiguous,
    /// -32005: the window has no room for the split: a block would get
    /// smaller than the minimum block size. Its data is a
    /// [`NoSpaceData`](crate::methods::session::NoSpaceData).
    NoSpace,
    /// -32006: the layout would need more cells than any window has
    /// (65,535 either way) to give every block the minimum size. Its data
    /// is a [`TooLargeData`](crate::methods::session::TooLargeData).
    TooLarge,
    /// Any other code.
    Other(i32),
}

impl ErrorCode {
    /// Every named code, in table order.
    pub const ALL: [ErrorCode; 12] = [
        ErrorCode::ParseError,
        ErrorCode::InvalidRequest,
        ErrorCode::MethodNotFound,
        ErrorCode::InvalidParams,
        ErrorCode::InternalError,
        ErrorCode::HandshakeRequired,
        ErrorCode::UnsupportedVersion,
        ErrorCode::PermissionDenied,
        ErrorCode::NotFound,
        ErrorCode::Ambiguous,
        ErrorCode::NoSpace,
        ErrorCode::TooLarge,
    ];

    pub const fn code(self) -> i32 {
        match self {
            ErrorCode::ParseError => -32700,
            ErrorCode::InvalidRequest => -32600,
            ErrorCode::MethodNotFound => -32601,
            ErrorCode::InvalidParams => -32602,
            ErrorCode::InternalError => -32603,
            ErrorCode::HandshakeRequired => -32000,
            ErrorCode::UnsupportedVersion => -32001,
            ErrorCode::PermissionDenied => -32002,
            ErrorCode::NotFound => -32003,
            ErrorCode::Ambiguous => -32004,
            ErrorCode::NoSpace => -32005,
            ErrorCode::TooLarge => -32006,
            ErrorCode::Other(c) => c,
        }
    }

    pub fn from_code(code: i32) -> Self {
        Self::ALL
            .into_iter()
            .find(|c| c.code() == code)
            .unwrap_or(ErrorCode::Other(code))
    }

    /// A stable snake_case name, for logs and the CLI's `--json` output.
    pub const fn name(self) -> &'static str {
        match self {
            ErrorCode::ParseError => "parse_error",
            ErrorCode::InvalidRequest => "invalid_request",
            ErrorCode::MethodNotFound => "method_not_found",
            ErrorCode::InvalidParams => "invalid_params",
            ErrorCode::InternalError => "internal_error",
            ErrorCode::HandshakeRequired => "handshake_required",
            ErrorCode::UnsupportedVersion => "unsupported_version",
            ErrorCode::PermissionDenied => "permission_denied",
            ErrorCode::NotFound => "not_found",
            ErrorCode::Ambiguous => "ambiguous",
            ErrorCode::NoSpace => "no_space",
            ErrorCode::TooLarge => "too_large",
            ErrorCode::Other(_) => "other",
        }
    }

    pub const fn default_message(self) -> &'static str {
        match self {
            ErrorCode::ParseError => "Parse error",
            ErrorCode::InvalidRequest => "Invalid request",
            ErrorCode::MethodNotFound => "Method not found",
            ErrorCode::InvalidParams => "Invalid params",
            ErrorCode::InternalError => "Internal error",
            ErrorCode::HandshakeRequired => "Handshake required",
            ErrorCode::UnsupportedVersion => "Unsupported protocol version",
            ErrorCode::PermissionDenied => "Permission denied",
            ErrorCode::NotFound => "Not found",
            ErrorCode::Ambiguous => "Ambiguous target",
            ErrorCode::NoSpace => "No space",
            ErrorCode::TooLarge => "Layout too large",
            ErrorCode::Other(_) => "Error",
        }
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i32(self.code())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        i32::deserialize(d).map(ErrorCode::from_code)
    }
}

impl JsonSchema for ErrorCode {
    fn schema_name() -> Cow<'static, str> {
        "ErrorCode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let known: Vec<i32> = Self::ALL.iter().map(|c| c.code()).collect();
        json_schema!({
            "description": "An error code. Known codes are listed in `examples`; receivers accept any integer.",
            "type": "integer",
            "format": "int32",
            "minimum": i32::MIN,
            "maximum": i32::MAX,
            "examples": known
        })
    }
}
