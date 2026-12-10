//! Where a server keeps its state.
//!
//! Each server has its own directory, `servers/<id>` under the state
//! directory:
//!
//! | Platform | State directory |
//! |---|---|
//! | Linux, FreeBSD and other Unix | `$XDG_STATE_HOME/baud`, else `~/.local/state/baud` |
//! | macOS | `~/Library/Application Support/baud` |
//! | Windows | `%LocalAppData%\baud` |
//! | Shared (system) server on Unix | [`SHARED_STATE_DIR`] |
//!
//! Directories are created 0700 and files 0600 (see [`Store`](super::Store)).

use std::fmt;
use std::path::{Path, PathBuf};

/// State directory of a shared server run by the system.
#[cfg(unix)]
pub const SHARED_STATE_DIR: &str = "/var/lib/baud";

/// The per-user state directory, or `None` if the environment doesn't say
/// where home is. The rule lives in [`baud_proto::local::state_dir`], since
/// clients need it too to find a server's socket on platforms without
/// `$XDG_RUNTIME_DIR`.
pub fn state_dir() -> Option<PathBuf> {
    baud_proto::local::state_dir()
}

/// The directory for server `server_id` under `state_dir`.
pub fn server_dir(state_dir: &Path, server_id: &str) -> Result<PathBuf, InvalidServerId> {
    let valid = !server_id.is_empty()
        && server_id.len() <= 64
        && server_id != "."
        && server_id != ".."
        && server_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(InvalidServerId(server_id.to_owned()));
    }
    Ok(state_dir.join("servers").join(server_id))
}

/// A server ID that can't be a single directory name. IDs are 1 to 64 ASCII
/// letters, digits, `-`, `_` and `.`, and not `.` or `..`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidServerId(pub String);

impl fmt::Display for InvalidServerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid server ID {:?}", self.0)
    }
}

impl std::error::Error for InvalidServerId {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_ids_are_one_path_component() {
        let base = Path::new("/s");
        assert_eq!(
            server_dir(base, "default").unwrap(),
            Path::new("/s/servers/default")
        );
        assert!(server_dir(base, "work-1.local_x").is_ok());
        for bad in ["", ".", "..", "a/b", "a\\b", "x y", &"a".repeat(65)] {
            assert!(server_dir(base, bad).is_err(), "{bad:?}");
        }
    }
}
