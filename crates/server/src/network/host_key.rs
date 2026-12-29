//! The server's host key: the Ed25519 key it presents to every client,
//! which clients pin when they pair.
//!
//! It lives in the server's state directory as `host_key`, a
//! [`baud_auth::key_file`] created on first use. A rotation ([`replace`])
//! puts a new key in its place; the old key's signature over the new one is
//! the listener's to send (`baud_transport::rotation`). Sealing it with the
//! OS keystore comes later.

use std::io;
use std::path::Path;

use baud_auth::SigningKey;
use baud_auth::key_file::{self, Kind};

/// The name of the file in the server's state directory.
pub const FILE_NAME: &str = "host_key";

/// Loads the host key at `path`, creating a new one if there is none.
pub fn load_or_create(path: &Path) -> io::Result<SigningKey> {
    key_file::load_or_create(path, Kind::Host)
}

/// Replaces the host key at `path` with a new one. The old secret is gone
/// once this returns.
pub fn replace(path: &Path) -> io::Result<SigningKey> {
    key_file::replace(path, Kind::Host)
}
