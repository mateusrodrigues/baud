//! Authentication and authorization for Baud.
//!
//! So far: device public keys ([`key`]) and their fingerprints
//! ([`fingerprint`]), in-memory signing keys ([`signing`]), access scopes
//! ([`scope`]), the authorized_devices file parser
//! ([`authorized_devices`]), the opt-in `~/.ssh/authorized_keys` source
//! ([`authorized_keys`], read safely with [`ssh_file`]), the merge of the
//! two ([`trust`]), the file a secret key is kept in ([`key_file`]), and
//! the pairing code, its link and its proofs ([`pairing`]). Peer
//! verification is in `baud-transport`, the scope checker in
//! `baud-server`. The audit log types come later.

#![forbid(unsafe_code)]

pub mod authorized_devices;
pub mod authorized_keys;
mod base64;
pub mod fingerprint;
pub mod key;
#[cfg(unix)]
pub mod key_file;
pub mod pairing;
pub mod scope;
pub mod signing;
pub mod ssh_file;
pub mod trust;

pub use authorized_devices::{Entry, ParseError, Parsed, PushRegistration};
pub use fingerprint::Fingerprint;
pub use key::{KeyAlgorithm, PublicKey};
pub use scope::Scope;
pub use signing::{Signature, SigningKey};

/// Text copied from input into an error, cut to a bounded length so a huge
/// line can't make a huge error message.
pub(crate) fn shorten(s: &str) -> String {
    const MAX: usize = 40;
    match s.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_owned(),
    }
}
