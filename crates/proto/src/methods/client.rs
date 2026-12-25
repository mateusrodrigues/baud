//! `client.*`: the connected clients. So far two notifications the server
//! sends: `client.set_clipboard`, which relays what a program in a pane
//! wrote to the clipboard (OSC 52) to the person's active client, and
//! `client.host_key_rotated`, which tells every client the server's new
//! host key.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ServerNotification;

// ---- client.set_clipboard ----

/// `client.set_clipboard`: a program wrote to the clipboard with OSC 52;
/// put `data` there. The server sends it to one client: the active one,
/// which the person last typed into, among those allowed to receive it
/// (see `spec/sequences.md`). It goes on frames connections only, in a
/// control frame.
///
/// The OSC 52 sequence itself still reaches every client that streams the
/// block, in its output. Clients must not act on that copy (or answer an
/// OSC 52 read): this notification is the only one to follow.
pub struct SetClipboard;

/// A selection a program can write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    /// The clipboard.
    Clipboard,
    /// The primary selection, on platforms that have one (X11, Wayland).
    /// Others ignore it.
    Primary,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetClipboardParams {
    /// The block whose program wrote it.
    pub block: String,
    /// The selections to write: one or both, each at most once.
    #[schemars(length(min = 1, max = 2), extend("uniqueItems" = true))]
    pub selections: Vec<Selection>,
    /// The data, as standard padded base64. Empty clears the selections.
    /// Usually UTF-8 text, but not always: a client that can only hold
    /// text decides what to do with other bytes.
    pub data: String,
}

// The data is whatever a program copied, maybe a secret.
impl std::fmt::Debug for SetClipboardParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetClipboardParams")
            .field("block", &self.block)
            .field("selections", &self.selections)
            .field(
                "data",
                &format_args!("<{} base64 characters>", self.data.len()),
            )
            .finish()
    }
}

impl ServerNotification for SetClipboard {
    const NAME: &'static str = "client.set_clipboard";
    const SUMMARY: &'static str = "Put what a program wrote with OSC 52 on this client's clipboard";
    type Params = SetClipboardParams;
}

// ---- client.host_key_rotated ----

/// `client.host_key_rotated`: the server replaced its host key with `key`
/// (`server.rotate_host_key`). Before trusting it, the client checks
/// `signature`: an Ed25519 signature by `previous`, which the client must
/// have pinned for this server, over the rotation statement (see
/// `spec/protocol.md`, "Host key rotation", and
/// `baud_transport::rotation`). If it checks out, the client adds `key` to
/// the server's pins (it may drop `previous` once it has connected with
/// the new key); if not, it ignores the notification.
///
/// Sent once, to every connection that asked for frames, in a control
/// frame. The connection it arrives on stays up.
pub struct HostKeyRotated;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostKeyRotatedParams {
    /// The key the server presented until now, in OpenSSH form.
    pub previous: String,
    /// The new host key, in OpenSSH form (`ssh-ed25519 <base64>`).
    pub key: String,
    /// `previous`'s Ed25519 signature over the rotation statement, as
    /// standard padded base64 of its 64 bytes.
    pub signature: String,
}

impl ServerNotification for HostKeyRotated {
    const NAME: &'static str = "client.host_key_rotated";
    const SUMMARY: &'static str = "The server's host key changed; the old key signed the new one";
    type Params = HostKeyRotatedParams;
}
