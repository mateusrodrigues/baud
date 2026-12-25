//! `server.*` calls beyond the handshake (`server.hello`, in the parent
//! module): the server's own keys and config. They need scope `full`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Access, Method, NoParams};

// ---- server.rotate_host_key ----

/// `server.rotate_host_key`: replace the server's host key (the key clients
/// pin) with a new Ed25519 key. The old key signs the new one, and every
/// connected client that asked for frames gets a `client.host_key_rotated`
/// notification with the signature, so it can pin the new key before it
/// reconnects. Connections open now stay up; new ones get the new key.
///
/// A client that wasn't connected sees an unknown key on its next
/// connection and must not trust it: it shows the fingerprint change and
/// the device pairs again.
pub struct RotateHostKey;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RotateHostKeyResult {
    /// The new host key in OpenSSH form (`ssh-ed25519 <base64>`).
    pub key: String,
    /// Its SHA-256 fingerprint, as `ssh-keygen -lf` prints it.
    pub fingerprint: String,
    /// The key it replaced, in OpenSSH form.
    pub previous: String,
    /// The replaced key's fingerprint.
    pub previous_fingerprint: String,
    /// How many connections were sent `client.host_key_rotated`.
    #[schemars(range(max = u32::MAX))]
    pub notified: u32,
}

impl Method for RotateHostKey {
    const NAME: &'static str = "server.rotate_host_key";
    const SUMMARY: &'static str = "Replace the host key, signed by the old one, and tell clients";
    const ACCESS: Access = Access::Server;
    type Params = NoParams;
    type Result = RotateHostKeyResult;
}
