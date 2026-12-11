//! Authentication and authorization for Baud.
//!
//! So far: device public keys ([`key`]) and their fingerprints
//! ([`fingerprint`]), in-memory signing keys ([`signing`]), access scopes
//! ([`scope`]) and the authorized_devices file parser
//! ([`authorized_devices`]). Pairing, peer verification, the scope checker
//! and the audit log types come later.

#![forbid(unsafe_code)]

pub mod authorized_devices;
mod base64;
pub mod fingerprint;
pub mod key;
pub mod scope;
pub mod signing;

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
