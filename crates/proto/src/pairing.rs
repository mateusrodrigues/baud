//! Pairing's one request, `pairing.enroll` (spec in `spec/protocol.md`,
//! "Pairing"): how a new device asks a server that is pairing to trust the
//! key it connected with.
//!
//! It isn't a control plane method: it goes on a connection of its own
//! kind (TLS ALPN `baud-pair/1`), where it is the only thing a client may
//! send, and the server knows the caller only by its key and by the proof
//! that it has the pairing code. So it isn't in [`methods::all`], no scope
//! grants it, and calling it on a normal connection is `method_not_found`.
//!
//! The message is a JSON-RPC request on one line, of at most
//! [`MAX_LINE`] bytes, on the first bidirectional stream the client opens;
//! the answer is a line on the same stream, and then the server closes the
//! connection. The refusals: `permission_denied` (the proof is wrong) and
//! `not_found` (the server isn't pairing: the code was used, expired, or
//! was closed after too many wrong proofs).
//!
//! [`methods::all`]: crate::methods::all

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::methods::{Access, Method};

/// The longest request or answer line, newline excluded.
pub const MAX_LINE: usize = 4096;

/// `pairing.enroll`: trust the key this connection was made with.
pub struct Enroll;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollParams {
    /// What to call the device, usually its host name: 1 to 64 characters,
    /// no control characters and no leading or trailing blanks. The server
    /// may use another label, chosen when the pairing was started.
    pub label: String,
    /// The device's proof that it knows the pairing code: HMAC-SHA-256, in
    /// standard padded base64.
    pub proof: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollResult {
    /// The server's proof that it knows the code too. The device checks it
    /// before it keeps the server's host key.
    pub proof: String,
    /// The label the device was given.
    pub label: String,
    /// The device's scope, as authorized_devices writes it.
    pub scope: String,
    /// What the server calls itself, usually its host name. Only a
    /// suggestion for what the client calls it.
    pub server: String,
}

impl Method for Enroll {
    const NAME: &'static str = "pairing.enroll";
    const SUMMARY: &'static str = "Trust the key this pairing connection was made with";
    /// Not checked against any scope (see the module's docs).
    const ACCESS: Access = Access::Connection;
    type Params = EnrollParams;
    type Result = EnrollResult;
}
