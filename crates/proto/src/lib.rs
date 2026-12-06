//! The wire protocol between Baud's server and its clients.
//!
//! The written specification lives in `spec/` (start at `spec/protocol.md`).
//! So far this crate holds the control plane: the JSON-RPC 2.0 envelope
//! ([`jsonrpc`]), its error codes ([`error`]), the methods and their typed
//! params and results ([`methods`]), protocol versions ([`version`]) and the
//! JSON Schemas generated from all of these ([`schema`]). The data plane's
//! binary frames come later (issue #25).

pub mod error;
pub mod jsonrpc;
pub mod methods;
pub mod schema;
mod strict;
pub mod version;

pub use error::ErrorCode;
pub use jsonrpc::{ErrorObject, Id, Message, Notification, Outcome, Request, Response};
pub use methods::Method;
pub use version::{PROTOCOL_VERSION, ProtocolVersion, VersionRange};
