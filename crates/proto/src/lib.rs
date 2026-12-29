//! The wire protocol between Baud's server and its clients.
//!
//! The written specification lives in `spec/` (start at `spec/protocol.md`).
//! This crate holds the control plane: the JSON-RPC 2.0 envelope
//! ([`jsonrpc`]), its error codes ([`error`]), the methods and their typed
//! params and results ([`methods`]), protocol versions ([`version`]), the
//! JSON Schemas generated from all of these ([`schema`]) and where a local
//! client finds the server's socket ([`local`]). The data plane's binary
//! frames are in [`frame`], and the one request a device that isn't
//! trusted yet may send is in [`pairing`].

pub mod error;
pub mod frame;
pub mod jsonrpc;
pub mod local;
pub mod methods;
pub mod pairing;
pub mod schema;
mod strict;
pub mod version;

pub use error::ErrorCode;
pub use jsonrpc::{ErrorObject, Id, Message, Notification, Outcome, Request, Response};
pub use methods::Method;
pub use version::{PROTOCOL_VERSION, ProtocolVersion, VersionRange};
