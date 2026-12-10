//! Authentication and authorization for Baud.
//!
//! So far: device public keys ([`key`]), access scopes ([`scope`]) and the
//! authorized_devices file parser ([`authorized_devices`]). Pairing, peer
//! verification, the scope checker and the audit log types come later.

#![forbid(unsafe_code)]

pub mod authorized_devices;
mod base64;
pub mod key;
pub mod scope;

pub use authorized_devices::{Entry, ParseError, Parsed, PushRegistration};
pub use key::PublicKey;
pub use scope::Scope;

/// Text copied from input into an error, cut to a bounded length so a huge
/// line can't make a huge error message.
pub(crate) fn shorten(s: &str) -> String {
    const MAX: usize = 40;
    match s.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_owned(),
    }
}
